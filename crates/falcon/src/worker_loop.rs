//! The API-key worker and durable idle summaries. Tokens are never printed.
use crate::core::{Response, Usage};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{error::Error, fs, io::Read, path::Path, sync::OnceLock, time::Duration};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Config {
    loop_worker: Option<LoopConfig>,
}
#[derive(Deserialize)]
struct LoopConfig {
    endpoint: String,
    model: String,
    #[serde(default = "default_idle")]
    idle_seconds: u64,
    #[serde(default = "default_tokens")]
    idle_tokens: i64,
    #[serde(default = "default_key")]
    api_key_env: String,
    #[serde(default = "default_tokens")]
    history_max_tokens: i64,
    #[serde(default = "default_response_bytes")]
    max_response_bytes: u64,
}
pub(crate) fn default_idle() -> u64 {
    900
}
pub(crate) fn default_tokens() -> i64 {
    32000
}
/// The variable the loop worker reads when `api_key_env` is not set.
const DEFAULT_KEY: &str = "FALCON_LOOP_API_KEY";
fn default_key() -> String {
    DEFAULT_KEY.into()
}
pub(crate) fn default_response_bytes() -> u64 {
    1024 * 1024
}
fn config(root: &Path) -> Result<Option<LoopConfig>> {
    let c: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    if let Some(c) = &c.loop_worker
        && (c.history_max_tokens < 1 || c.max_response_bytes == 0)
    {
        return Err("history_max_tokens and max_response_bytes must be positive".into());
    }
    Ok(c.loop_worker)
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// The API key, taken out of the process environment by `capture_key`.
static KEY: OnceLock<Option<String>> = OnceLock::new();

/// Moves the key named by `api_key_env` from the environment into memory, so no
/// command-line worker (or its supervisor or MCP server) inherits it. Must run
/// before any thread starts.
pub(crate) fn capture_key(root: &Path) {
    let name = match config(root) {
        Ok(Some(c)) => c.api_key_env,
        _ => default_key(),
    };
    let key = if valid_env_name(&name) {
        let key = std::env::var(&name).ok();
        // SAFETY: called from `main` while the process is still single-threaded.
        unsafe {
            std::env::remove_var(&name);
        }
        key
    } else {
        None
    };
    // The default name leaves the environment too, whatever `api_key_env` says: a
    // copy of the key under it would otherwise reach the command-line workers.
    // SAFETY: called from `main` while the process is still single-threaded.
    unsafe {
        std::env::remove_var(DEFAULT_KEY);
    }
    let _ = KEY.set(key);
}

fn api_key(c: &LoopConfig) -> Result<Option<String>> {
    if !valid_env_name(&c.api_key_env) {
        return Err("invalid api_key_env variable name".into());
    }
    Ok(match KEY.get() {
        Some(key) => key.clone(),
        None => std::env::var(&c.api_key_env).ok(),
    })
}

/// Agents that opted into idle compaction, with the model their summaries use.
/// Empty without `[loop_worker]`, since nothing is compacted then.
pub(crate) fn idle_compaction(root: &Path) -> Result<Vec<(String, String)>> {
    let Some(c) = config(root)? else {
        return Ok(Vec::new());
    };
    Ok(crate::core::idle_compaction_agents(root)?
        .into_iter()
        .map(|agent| (agent, c.model.clone()))
        .collect())
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch("CREATE TABLE IF NOT EXISTS compactions (agent TEXT NOT NULL, through_turn INTEGER NOT NULL, summary TEXT NOT NULL, created_at INTEGER NOT NULL DEFAULT (unixepoch()), PRIMARY KEY(agent,through_turn)); CREATE TABLE IF NOT EXISTS compaction_locks (agent TEXT PRIMARY KEY, through_turn INTEGER NOT NULL, claimed_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS turn_completion (turn_id INTEGER PRIMARY KEY, completed_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS compaction_backoff (agent TEXT PRIMARY KEY, failures INTEGER NOT NULL, retry_at INTEGER NOT NULL);")?;
    Ok(())
}

/// The latest summary and the completed turns after it that fit the token budget.
struct History {
    last: i64,
    summary: Option<String>,
    turns: Vec<(String, String)>,
}

/// A rough, tokenizer-free estimate: four bytes per token.
fn estimate(bytes: usize) -> i64 {
    bytes.div_ceil(4) as i64
}

fn history(db: &rusqlite::Connection, agent: &str, max_tokens: i64) -> Result<History> {
    let summary: Option<(i64,String)> = db.query_row("SELECT through_turn,summary FROM compactions WHERE agent=?1 ORDER BY through_turn DESC LIMIT 1",[agent],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let (after, summary) = summary.map_or((0, None), |(id, s)| (id, Some(s)));
    let mut q=db.prepare("SELECT turns.id,turns.prompt,turns.response FROM turns JOIN tasks ON tasks.id=turns.task_id WHERE tasks.agent=?1 AND turns.id>?2 AND turns.superseded=0 AND turns.quota_exhausted=0 AND turns.worker!='loop-compaction' AND tasks.status='completed' ORDER BY turns.id")?;
    let rows = q
        .query_map(params![agent, after], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let last = rows.last().map_or(after, |row| row.0);
    // Newest turns first until the budget is spent; older turns stay only in SQLite.
    let mut budget = max_tokens - summary.as_deref().map_or(0, |s| estimate(s.len()));
    let mut turns = Vec::new();
    for (_, prompt, response) in rows.into_iter().rev() {
        let cost = estimate(prompt.len() + response.len());
        if cost > budget {
            break;
        }
        budget -= cost;
        turns.push((prompt, response));
    }
    turns.reverse();
    Ok(History {
        last,
        summary,
        turns,
    })
}

impl History {
    fn text(&self) -> String {
        let mut text = self
            .summary
            .as_ref()
            .map_or(String::new(), |s| format!("Session summary:\n{s}\n"));
        for (prompt, response) in &self.turns {
            text.push_str(&format!("User: {prompt}\nAssistant: {response}\n"));
        }
        text
    }
}

fn request(c: &LoopConfig, model: &str, messages: Vec<Value>, timeout: u64) -> Result<Response> {
    let url = reqwest::Url::parse(&c.endpoint)?;
    let local = url
        .host_str()
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1");
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return Err("loop endpoint must use HTTPS or loopback HTTP".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("loop endpoint must not contain credentials".into());
    }
    let key = api_key(c)?;
    if !local && key.as_deref().is_none_or(str::is_empty) {
        return Err("loop API key missing: inject it with keytwig run".into());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut call = client
        .post(url)
        .json(&json!({"model": model, "messages": messages}));
    if let Some(key) = key {
        call = call.bearer_auth(key);
    }
    let http = call.send()?;
    let status = http.status();
    if status.is_redirection() {
        return Err(format!(
            "loop endpoint answered with a redirect ({status}); redirects are not followed, point endpoint at the final URL"
        )
        .into());
    }
    let http = http.error_for_status()?;
    // Read at most one byte past the cap: an oversized answer is refused, never buffered.
    let mut body = Vec::new();
    http.take(c.max_response_bytes + 1).read_to_end(&mut body)?;
    if body.len() as u64 > c.max_response_bytes {
        return Err(format!("loop response exceeds {} bytes", c.max_response_bytes).into());
    }
    let value: Value = serde_json::from_slice(&body)?;
    let text = value["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("loop response has no content")?
        .to_owned();
    let input = value["usage"]["prompt_tokens"]
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or("loop response has no valid prompt token usage")?;
    let output = value["usage"]["completion_tokens"]
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or("loop response has no valid completion token usage")?;
    let cached = value["usage"]["prompt_tokens_details"]["cached_tokens"]
        .as_i64()
        .unwrap_or(0);
    if cached < 0 || cached > input {
        return Err("loop response has invalid cached token usage".into());
    }
    Ok(Response {
        text,
        model: Some(model.to_owned()),
        usage: vec![Usage {
            input,
            cache_read: cached,
            cache_write: 0,
            output,
            cache_write_reported: false,
            input_interpreted: false,
        }],
        error: None,
        quota_exhausted: false,
        overage: false,
    })
}

/// Instructions first, unchanged across turns, so the provider can cache the prefix;
/// then the latest summary, the newer turns within `history_max_tokens`, the prompt.
pub(crate) fn run(
    root: &Path,
    agent_dir: &Path,
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
) -> Result<Response> {
    let c = config(root)?.ok_or("loop_worker configuration missing")?;
    let agent = agent_dir
        .file_name()
        .and_then(|x| x.to_str())
        .ok_or("invalid agent name")?;
    let (db, _) = crate::core::database(root)?;
    let past = history(&db, agent, c.history_max_tokens)?;
    let mut messages = vec![json!({"role": "system", "content": instructions})];
    if let Some(summary) = &past.summary {
        messages.push(json!({"role": "system", "content": format!("Session summary:\n{summary}")}));
    }
    for (question, answer) in &past.turns {
        messages.push(json!({"role": "user", "content": question}));
        messages.push(json!({"role": "assistant", "content": answer}));
    }
    messages.push(json!({"role": "user", "content": prompt}));
    request(&c, model, messages, timeout)
}

/// Summarizes idle sessions of agents with `idle_compaction = true`. A failure
/// postpones that agent with a growing delay and does not stop the others.
pub(crate) fn compact(root: &Path) -> Result<()> {
    let Some(c) = config(root)? else {
        return Ok(());
    };
    if c.idle_seconds == 0 || c.idle_tokens < 1 {
        return Err("idle_seconds and idle_tokens must be positive".into());
    }
    let agents = crate::core::idle_compaction_agents(root)?;
    if agents.is_empty() {
        return Ok(());
    }
    let (mut db, _) = crate::core::database(root)?;
    let mut failed = 0;
    for agent in agents {
        if let Err(error) = compact_agent(&mut db, &c, &agent) {
            failed += 1;
            // 60 s after the first failure, doubling up to six hours.
            let delay: i64 = db.query_row("INSERT INTO compaction_backoff(agent,failures,retry_at) VALUES (?1,1,unixepoch()+60) ON CONFLICT(agent) DO UPDATE SET failures=failures+1, retry_at=unixepoch()+min(60 << min(failures,9), 21600) RETURNING retry_at-unixepoch()",[&agent],|r|r.get(0))?;
            eprintln!(
                "falcon: idle compaction for agent {agent} failed: {error}; next attempt in {delay} s"
            );
        }
    }
    if failed > 0 {
        return Err(format!("idle compaction failed for {failed} agent(s)").into());
    }
    Ok(())
}

fn compact_agent(db: &mut rusqlite::Connection, c: &LoopConfig, agent: &str) -> Result<()> {
    let waiting: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM compaction_backoff WHERE agent=?1 AND retry_at > unixepoch())",
        [agent],
        |r| r.get(0),
    )?;
    if waiting {
        return Ok(());
    }
    let past = history(db, agent, c.history_max_tokens)?;
    let last = past.last;
    if last == 0 || past.turns.is_empty() {
        return Ok(());
    }
    let already: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM compactions WHERE agent=?1 AND through_turn=?2)",
        params![agent, last],
        |r| r.get(0),
    )?;
    if already {
        return Ok(());
    }
    let info:Option<(i64,i64)>=db.query_row("SELECT coalesce((SELECT input + output FROM ledger WHERE turn_id=turns.id ORDER BY id DESC LIMIT 1),0), unixepoch() - coalesce((SELECT completed_at FROM turn_completion WHERE turn_id=turns.id), unixepoch(tasks.created_at)) FROM turns JOIN tasks ON tasks.id=turns.task_id WHERE turns.id=?1",[last],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((tokens, idle)) = info else {
        return Ok(());
    };
    if tokens <= c.idle_tokens || idle < c.idle_seconds as i64 {
        return Ok(());
    }
    // Claim before a paid request, so two daemons cannot buy the same summary.
    let claimed = db.execute("INSERT INTO compaction_locks(agent,through_turn,claimed_at) SELECT ?1,?2,unixepoch() WHERE NOT EXISTS (SELECT 1 FROM tasks WHERE agent=?1 AND status IN ('queued','running')) AND NOT EXISTS (SELECT 1 FROM compactions WHERE agent=?1 AND through_turn=?2) ON CONFLICT(agent) DO UPDATE SET through_turn=excluded.through_turn,claimed_at=excluded.claimed_at WHERE claimed_at < unixepoch()-300",params![agent,last])?;
    if claimed == 0 {
        return Ok(());
    }
    let messages = vec![
        json!({"role": "system", "content": "Summarize this session faithfully, preserving decisions, facts, unresolved work and paths. Return only the summary."}),
        json!({"role": "user", "content": past.text()}),
    ];
    let response = match request(c, &c.model, messages, 120) {
        Ok(value) => value,
        Err(error) => {
            db.execute(
                "DELETE FROM compaction_locks WHERE agent=?1 AND through_turn=?2",
                params![agent, last],
            )?;
            return Err(error);
        }
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR IGNORE INTO compactions(agent,through_turn,summary) VALUES (?1,?2,?3)",
        params![agent, last, response.text],
    )?;
    // Every paid request must be recorded, including duplicate concurrent summaries.
    tx.execute(
        "INSERT INTO tasks(agent,prompt,status) VALUES (?1,'[idle compaction]','completed')",
        [agent],
    )?;
    let task = tx.last_insert_rowid();
    tx.execute("INSERT INTO turns(task_id,prompt,response,worker,model,superseded) VALUES (?1,'[idle compaction]',?2,'loop-compaction',?3,0)",params![task,response.text,c.model])?;
    let turn = tx.last_insert_rowid();
    let usage = &response.usage[0];
    tx.execute("INSERT INTO ledger(task_id,turn_id,agent,worker,model,input,cache_read,cache_write,output,cache_write_reported,input_interpreted) VALUES (?1,?2,?3,'loop-compaction',?4,?5,?6,?7,?8,?9,0)",params![task,turn,agent,c.model,usage.input,usage.cache_read,usage.cache_write,usage.output,usage.cache_write_reported])?;
    tx.execute(
        "DELETE FROM compaction_locks WHERE agent=?1 AND through_turn=?2",
        params![agent, last],
    )?;
    tx.execute("DELETE FROM compaction_backoff WHERE agent=?1", [agent])?;
    tx.commit()?;
    Ok(())
}
