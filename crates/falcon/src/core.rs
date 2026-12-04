use std::{
    error::Error,
    fs,
    path::{Component, Path, PathBuf},
};

use rusqlite::{Connection, Transaction, params};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
pub(crate) struct Config {
    database: PathBuf,
    pub(crate) agents_dir: PathBuf,
    #[serde(default = "default_timeout")]
    worker_timeout_seconds: u64,
    /// Starts Falcon's MCP server in every worker session (`mcp` feature).
    #[serde(default)]
    mcp: bool,
    /// Checked here so every command refuses a cap the MCP server would refuse.
    mcp_output_cap_tokens: Option<usize>,
}
pub(crate) fn default_timeout() -> u64 {
    120
}

/// Smallest `mcp_output_cap_tokens`: below it the `skill_load` excerpt and the
/// `output_read` chunks no longer fit, and saved outputs become unreadable.
pub(crate) const MIN_MCP_OUTPUT_CAP_TOKENS: usize = 1_000;
pub(crate) const DEFAULT_MCP_OUTPUT_CAP_TOKENS: usize = 8_000;

pub(crate) fn check_output_cap(tokens: Option<usize>) -> Result<()> {
    match tokens {
        Some(tokens) if tokens < MIN_MCP_OUTPUT_CAP_TOKENS => Err(format!(
            "mcp_output_cap_tokens must be at least {MIN_MCP_OUTPUT_CAP_TOKENS} (got {tokens})"
        )
        .into()),
        _ => Ok(()),
    }
}

pub(crate) fn load_config(root: &Path) -> Result<Config> {
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    check_output_cap(config.mcp_output_cap_tokens)?;
    Ok(config)
}

/// One subscription an agent can run on: which CLI and model.
#[derive(Deserialize)]
pub(crate) struct WorkerSpec {
    pub(crate) worker: String,
    model: String,
    mcp: Option<bool>,
    response_file: Option<PathBuf>,
    pub(crate) command: Option<PathBuf>,
    #[cfg(feature = "worker-agy")]
    pub(crate) binary: Option<PathBuf>,
}

/// `agent.toml`: the primary worker at top level, then `[[failover]]` entries tried
/// in order when the previous worker reports an exhausted quota.
#[derive(Deserialize)]
pub(crate) struct Agent {
    #[serde(flatten)]
    primary: WorkerSpec,
    #[serde(default)]
    failover: Vec<WorkerSpec>,
    /// Opt-in: idle sessions of this agent are summarized by the paid `loop` worker.
    #[serde(default)]
    idle_compaction: bool,
}

impl Agent {
    fn validate(&self) -> Result<()> {
        for spec in self.chain() {
            let available = (spec.worker == "fake" && cfg!(feature = "worker-fake"))
                || (spec.worker == "claude" && cfg!(feature = "worker-claude"))
                || (spec.worker == "codex" && cfg!(feature = "worker-codex"))
                || (spec.worker == "agy" && cfg!(feature = "worker-agy"))
                || (spec.worker == "loop" && cfg!(feature = "worker-loop"));
            if !available {
                return Err(format!("worker unavailable: {}", spec.worker).into());
            }
        }
        if self.idle_compaction && !self.chain().any(|spec| spec.worker == "loop") {
            return Err("idle_compaction requires a loop worker in agent.toml".into());
        }
        Ok(())
    }

    pub(crate) fn chain(&self) -> impl Iterator<Item = &WorkerSpec> {
        std::iter::once(&self.primary).chain(&self.failover)
    }
}

/// Every worker run for one task attempt, in order, and the error that stopped the
/// chain before a worker could answer, if any.
pub(crate) struct Chain {
    pub results: Vec<WorkerResult>,
    pub error: Option<Box<dyn Error>>,
}

/// How a worker CLI starts Falcon's MCP server:
/// `falcon __mcp --root .. --agent .. [--task ..]`.
#[cfg_attr(
    not(any(feature = "worker-claude", feature = "worker-codex")),
    allow(dead_code)
)]
pub(crate) struct McpServer {
    pub command: PathBuf,
    pub args: Vec<String>,
}

impl McpServer {
    /// The server for this agent's sessions, if `falcon.toml` enables it.
    fn configured(config: &Config, root: &Path, agent_name: &str) -> Result<Option<Self>> {
        if !config.mcp {
            return Ok(None);
        }
        if !cfg!(feature = "mcp") {
            return Err("mcp = true requires a Falcon built with the mcp feature".into());
        }
        let root = root.canonicalize()?;
        let root = root.to_str().ok_or("Falcon root path is not UTF-8")?;
        Ok(Some(Self {
            command: std::env::current_exe()?,
            args: ["__mcp", "--root", root, "--agent", agent_name]
                .map(String::from)
                .to_vec(),
        }))
    }

    /// Tells the server which task the session works on, so tools that depend on
    /// the current task (such as `delegate`) do not have to guess it.
    fn for_task(mut self, task_id: i64) -> Self {
        self.args.push("--task".into());
        self.args.push(task_id.to_string());
        self
    }
}

pub(crate) struct WorkerResult {
    pub worker: String,
    pub model: String,
    pub mcp_enabled: bool,
    pub response: Response,
}

/// Rejects agent names that are not one plain path component.
pub(crate) fn single_component(agent_name: &str) -> Result<()> {
    let mut parts = Path::new(agent_name).components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return Err("agent name must be a single path component".into());
    }
    Ok(())
}

pub(crate) fn validate_agent(root: &Path, name: &str) -> Result<()> {
    checked_agent(root, name).map(|_| ())
}

pub(crate) fn checked_agent(root: &Path, name: &str) -> Result<Agent> {
    single_component(name)?;
    let config = load_config(root)?;
    if config.mcp && !cfg!(feature = "mcp") {
        return Err("mcp = true requires a Falcon built with the mcp feature".into());
    }
    let dir = root.join(&config.agents_dir).join(name);
    let agent = load_agent(&dir)?;
    agent.validate()?;
    validate_mcp(&agent, config.mcp)?;
    // Workers read the instructions at run time; check them now so the task cannot fail later.
    read_instructions(&dir)?;
    Ok(agent)
}

fn load_agent(dir: &Path) -> Result<Agent> {
    Ok(toml::from_str(&fs::read_to_string(
        dir.join("agent.toml"),
    )?)?)
}

/// The agent's instructions; a missing file is reported with its path.
fn read_instructions(agent_dir: &Path) -> Result<String> {
    let path = agent_dir.join("AGENTS.md");
    fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()).into())
}

pub(crate) fn invalid_agents(root: &Path) -> Result<Vec<(String, String)>> {
    let config = load_config(root)?;
    if config.mcp && !cfg!(feature = "mcp") {
        return Err("mcp = true requires a Falcon built with the mcp feature".into());
    }
    let agents_dir = root.join(&config.agents_dir);
    if !agents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut invalid = Vec::new();
    for entry in fs::read_dir(agents_dir)? {
        let entry = entry?;
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Err(error) = validate_agent(root, &name) {
            invalid.push((name, error.to_string()));
        }
    }
    invalid.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(invalid)
}

/// Valid agents that opted into idle compaction (`idle_compaction = true`), by name.
#[cfg(feature = "worker-loop")]
pub(crate) fn idle_compaction_agents(root: &Path) -> Result<Vec<String>> {
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let agents_dir = root.join(&config.agents_dir);
    if !agents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut enabled = Vec::new();
    for entry in fs::read_dir(agents_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() || validate_agent(root, &name).is_err() {
            continue;
        }
        let agent: Agent = toml::from_str(&fs::read_to_string(entry.path().join("agent.toml"))?)?;
        if agent.idle_compaction {
            enabled.push(name);
        }
    }
    enabled.sort();
    Ok(enabled)
}

pub(crate) fn run_worker(root: &Path, agent_name: &str, prompt: &str, task_id: i64) -> Chain {
    let loaded: Result<(PathBuf, String, Agent, u64, Option<McpServer>)> = (|| {
        let mut parts = Path::new(agent_name).components();
        if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
            return Err("agent name must be a single path component".into());
        }
        let config = load_config(root)?;
        let dir = root.join(&config.agents_dir).join(agent_name);
        let instructions = read_instructions(&dir)?;
        let agent = load_agent(&dir)?;
        agent.validate()?;
        let mcp = McpServer::configured(&config, root, agent_name)?;
        validate_mcp(&agent, mcp.is_some())?;
        let mcp = mcp.map(|server| server.for_task(task_id));
        Ok((dir, instructions, agent, config.worker_timeout_seconds, mcp))
    })();
    #[cfg(feature = "twig")]
    let prompt = &match loaded {
        Ok(_) => crate::twig::with_context(root, prompt),
        Err(_) => prompt.to_owned(),
    };
    match loaded {
        Ok((dir, instructions, agent, timeout, mcp)) => run_chain(
            &agent,
            root,
            &dir,
            &instructions,
            prompt,
            timeout,
            mcp.as_ref(),
        ),
        Err(error) => Chain {
            results: Vec::new(),
            error: Some(error),
        },
    }
}

fn validate_mcp(agent: &Agent, enabled: bool) -> Result<()> {
    for spec in agent.chain() {
        if enabled && spec.mcp != Some(false) && !matches!(spec.worker.as_str(), "claude" | "codex")
        {
            return Err(format!(
                "worker {} does not support mcp; set mcp = false explicitly for that worker",
                spec.worker
            )
            .into());
        }
        if !enabled && spec.mcp == Some(true) {
            return Err("worker mcp = true requires mcp = true in falcon.toml".into());
        }
    }
    Ok(())
}

/// Runs the agent's workers in order. A worker that reports an exhausted quota hands
/// the same prompt to the next one; any other outcome ends the chain.
fn run_chain(
    agent: &Agent,
    root: &Path,
    dir: &Path,
    instructions: &str,
    prompt: &str,
    timeout: u64,
    mcp: Option<&McpServer>,
) -> Chain {
    let mut results: Vec<WorkerResult> = Vec::new();
    let mut workers = agent.chain().peekable();
    while let Some(spec) = workers.next() {
        if let Some(last) = results.last() {
            eprintln!(
                "falcon: {}/{} is out of quota, switching to {}/{}",
                last.worker, last.model, spec.worker, spec.model
            );
        }
        let worker_mcp = if spec.mcp == Some(false) { None } else { mcp };
        match invoke(spec, root, dir, instructions, prompt, timeout, worker_mcp) {
            Ok(response) => {
                let quota = response.quota_exhausted;
                results.push(WorkerResult {
                    worker: spec.worker.clone(),
                    model: spec.model.clone(),
                    mcp_enabled: worker_mcp.is_some(),
                    response,
                });
                if !quota {
                    break;
                }
                if workers.peek().is_none() {
                    let last = &mut results.last_mut().expect("just pushed").response;
                    last.error = Some(format!(
                        "every worker is out of quota (last: {})",
                        last.error.as_deref().unwrap_or("quota exhausted")
                    ));
                }
            }
            Err(error) => {
                return Chain {
                    results,
                    error: Some(error),
                };
            }
        }
    }
    Chain {
        results,
        error: None,
    }
}

pub(crate) struct Response {
    pub text: String,
    pub model: Option<String>,
    pub usage: Vec<Usage>,
    pub error: Option<String>,
    /// The worker refused the turn because the subscription quota or rate limit is
    /// exhausted; the task may move to the next worker in `agent.toml`.
    pub quota_exhausted: bool,
    pub overage: bool,
}

pub(crate) struct Usage {
    pub input: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    pub cache_write_reported: bool,
    /// Input rebuilt by Falcon from a worker convention, not a total the worker reported.
    pub input_interpreted: bool,
}

pub(crate) fn save_response(
    tx: &Transaction<'_>,
    task_id: i64,
    prompt: &str,
    agent_name: &str,
    result: &WorkerResult,
    superseded: bool,
) -> rusqlite::Result<()> {
    let response = &result.response;
    tx.execute(
        "INSERT INTO turns (task_id, prompt, response, superseded, worker, model, quota_exhausted, mcp_enabled, overage) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![task_id, prompt, response.text, superseded, result.worker, response.model.as_deref().unwrap_or(&result.model), response.quota_exhausted, result.mcp_enabled, response.overage],
    )?;
    let turn_id = tx.last_insert_rowid();
    #[cfg(feature = "worker-loop")]
    tx.execute(
        "INSERT INTO turn_completion(turn_id,completed_at) VALUES (?1,unixepoch())",
        [turn_id],
    )?;
    for usage in &response.usage {
        tx.execute("INSERT INTO ledger (task_id, turn_id, agent, worker, model, input, cache_read, cache_write, output, cache_write_reported, input_interpreted, mcp_enabled, overage) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)", params![task_id, turn_id, agent_name, result.worker, response.model.as_deref().unwrap_or(&result.model), usage.input, usage.cache_read, usage.cache_write, usage.output, usage.cache_write_reported, usage.input_interpreted, result.mcp_enabled, response.overage])?;
    }
    let status = if response.error.is_some() {
        "failed"
    } else {
        "completed"
    };
    if !superseded {
        tx.execute(
            "UPDATE tasks SET status = ?1 WHERE id = ?2",
            params![status, task_id],
        )?;
    }
    Ok(())
}

pub(crate) fn database(root: &Path) -> Result<(Connection, PathBuf)> {
    let config = load_config(root)?;
    let path = root.join(config.database);
    let mut db = Connection::open(&path)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA foreign_keys = ON;")?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS tasks (
           id INTEGER PRIMARY KEY, agent TEXT NOT NULL, prompt TEXT NOT NULL,
           status TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );
         CREATE TABLE IF NOT EXISTS turns (
           id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id),
           prompt TEXT NOT NULL, response TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS ledger (
           id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id),
           turn_id INTEGER NOT NULL REFERENCES turns(id), agent TEXT NOT NULL,
           worker TEXT NOT NULL, model TEXT NOT NULL, input INTEGER NOT NULL,
           cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, output INTEGER NOT NULL,
           ts TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );"
    )?;
    let has_known_flag = {
        let mut stmt = tx.prepare("PRAGMA table_info(ledger)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "cache_write_reported")
    };
    if !has_known_flag {
        tx.execute(
            "ALTER TABLE ledger ADD COLUMN cache_write_reported INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    let has_superseded = {
        let mut stmt = tx.prepare("PRAGMA table_info(turns)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "superseded")
    };
    if !has_superseded {
        tx.execute(
            "ALTER TABLE turns ADD COLUMN superseded INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let has_interpreted = {
        let mut stmt = tx.prepare("PRAGMA table_info(ledger)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "input_interpreted")
    };
    if !has_interpreted {
        tx.execute(
            "ALTER TABLE ledger ADD COLUMN input_interpreted INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    let has_overage = {
        let mut stmt = tx.prepare("PRAGMA table_info(ledger)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "overage")
    };
    if !has_overage {
        tx.execute(
            "ALTER TABLE ledger ADD COLUMN overage INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    for (name, definition) in [
        ("worker", "TEXT"),
        ("model", "TEXT"),
        ("quota_exhausted", "INTEGER NOT NULL DEFAULT 0"),
        ("mcp_enabled", "INTEGER"),
        ("overage", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let exists = {
            let mut stmt = tx.prepare("PRAGMA table_info(turns)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            names
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .any(|column| column == name)
        };
        if !exists {
            tx.execute_batch(&format!("ALTER TABLE turns ADD COLUMN {name} {definition}"))?;
        }
    }
    let has_mcp = {
        let mut stmt = tx.prepare("PRAGMA table_info(ledger)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "mcp_enabled")
    };
    if !has_mcp {
        tx.execute("ALTER TABLE ledger ADD COLUMN mcp_enabled INTEGER", [])?;
    }
    #[cfg(feature = "worker-loop")]
    crate::worker_loop::migrate(&tx)?;
    tx.commit()?;
    Ok((db, path))
}

pub(crate) fn run(root: &Path, agent_name: &str, prompt: &str) -> Result<String> {
    run_observed(root, agent_name, prompt, &mut |_| {})
}

/// Like [`run`], and calls `started` with the task id once the task row exists, so
/// a caller can mark the task failed if Falcon is stopped during the turn.
pub(crate) fn run_observed(
    root: &Path,
    agent_name: &str,
    prompt: &str,
    started: &mut dyn FnMut(i64),
) -> Result<String> {
    single_component(agent_name)?;
    let config = load_config(root)?;
    let agent_dir = root.join(&config.agents_dir).join(agent_name);
    let instructions = read_instructions(&agent_dir)?;
    let agent: Agent = toml::from_str(&fs::read_to_string(agent_dir.join("agent.toml"))?)?;
    agent.validate()?;
    let mcp = McpServer::configured(&config, root, agent_name)?;
    validate_mcp(&agent, mcp.is_some())?;
    let (mut db, _) = database(root)?;
    db.execute(
        "INSERT INTO tasks (agent, prompt, status) VALUES (?1, ?2, 'running')",
        params![agent_name, prompt],
    )?;
    let task_id = db.last_insert_rowid();
    started(task_id);
    let mcp = mcp.map(|server| server.for_task(task_id));
    #[cfg(feature = "twig")]
    let worker_prompt = &crate::twig::with_context(root, prompt);
    #[cfg(not(feature = "twig"))]
    let worker_prompt = prompt;
    let chain = run_chain(
        &agent,
        root,
        &agent_dir,
        &instructions,
        worker_prompt,
        config.worker_timeout_seconds,
        mcp.as_ref(),
    );
    let saved: Result<()> = (|| {
        let tx = db.transaction()?;
        for result in &chain.results {
            save_response(&tx, task_id, prompt, agent_name, result, false)?;
        }
        tx.commit()?;
        Ok(())
    })();
    if let Err(error) = saved {
        db.execute(
            "UPDATE tasks SET status = 'failed' WHERE id = ?1",
            [task_id],
        )?;
        return Err(error);
    }
    if let Some(error) = chain.error {
        db.execute(
            "UPDATE tasks SET status = 'failed' WHERE id = ?1",
            [task_id],
        )?;
        return Err(error);
    }
    let last = chain
        .results
        .into_iter()
        .last()
        .ok_or("agent has no worker")?;
    if let Some(error) = last.response.error {
        return Err(error.into());
    }
    Ok(last.response.text)
}

/// For a sandboxed worker with Falcon's MCP server: the server runs on the
/// host behind a socket in a folder of this turn, which only this sandbox gets
/// (the worker cannot reach the database), and the CLI gets a relay to it. The
/// broker lives as long as the returned value.
#[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
type Relayed = (Option<Box<dyn std::any::Any>>, Option<McpServer>);

#[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
fn sandboxed_mcp(
    sandbox: Option<&mut crate::sandbox::Policy>,
    mcp: Option<&McpServer>,
) -> Result<Relayed> {
    #[cfg(feature = "mcp")]
    if let (Some(policy), Some(server)) = (sandbox, mcp) {
        let broker = crate::mcp_broker::Broker::start(&policy.root, &policy.workspace, server)?;
        policy.write.push(broker.dir().to_path_buf());
        let relayed = broker.relayed()?;
        return Ok((Some(Box::new(broker)), Some(relayed)));
    }
    #[cfg(not(feature = "mcp"))]
    let _ = (sandbox, mcp);
    Ok((None, None))
}

/// The agent an agent directory belongs to: its folder name.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
fn agent_name(dir: &Path) -> Result<&str> {
    dir.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid agent directory".into())
}

fn invoke(
    agent: &WorkerSpec,
    root: &Path,
    dir: &Path,
    instructions: &str,
    prompt: &str,
    timeout: u64,
    mcp: Option<&McpServer>,
) -> Result<Response> {
    if !(1..=86400).contains(&timeout) {
        return Err("worker_timeout_seconds must be between 1 and 86400".into());
    }
    #[cfg(feature = "worker-loop")]
    if agent.worker == "loop" {
        return crate::worker_loop::run(root, dir, &agent.model, instructions, prompt, timeout);
    }
    #[cfg(feature = "worker-fake")]
    if agent.worker == "fake" {
        let file = agent
            .response_file
            .as_ref()
            .ok_or("fake worker requires response_file")?;
        return crate::worker_fake::run(&dir.join(file), instructions, prompt);
    }
    #[cfg(feature = "worker-agy")]
    if agent.worker == "agy" {
        return crate::worker_agy::run(
            agent.binary.as_deref(),
            &agent.model,
            instructions,
            prompt,
            timeout,
            crate::sandbox::Policy::for_worker(root, "agy", agent_name(dir)?)?.as_ref(),
        );
    }
    #[cfg(feature = "worker-claude")]
    if agent.worker == "claude" {
        let mut sandbox = crate::sandbox::Policy::for_worker(root, "claude", agent_name(dir)?)?;
        let (_broker, relayed) = sandboxed_mcp(sandbox.as_mut(), mcp)?;
        return crate::worker_claude::run(
            &agent.model,
            instructions,
            prompt,
            timeout,
            relayed.as_ref().or(mcp),
            sandbox.as_ref(),
        );
    }
    #[cfg(feature = "worker-codex")]
    if agent.worker == "codex" {
        let mut sandbox = crate::sandbox::Policy::for_worker(root, "codex", agent_name(dir)?)?;
        let (_broker, relayed) = sandboxed_mcp(sandbox.as_mut(), mcp)?;
        return crate::worker_codex::run(
            agent.command.as_deref(),
            root,
            &agent.model,
            instructions,
            prompt,
            timeout,
            relayed.as_ref().or(mcp),
            sandbox.as_ref(),
        );
    }
    let _ = (
        mcp,
        root,
        dir,
        instructions,
        prompt,
        &agent.response_file,
        &agent.command,
        timeout,
    );
    Err(format!("worker unavailable: {}", agent.worker).into())
}
