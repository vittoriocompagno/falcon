use std::{
    error::Error,
    fs,
    path::{Component, Path, PathBuf},
};

use rusqlite::{Connection, Transaction, params};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Config {
    database: PathBuf,
    agents_dir: PathBuf,
    #[serde(default = "default_timeout")]
    worker_timeout_seconds: u64,
    /// Starts Falcon's MCP server in every worker session (`mcp` feature).
    #[serde(default)]
    mcp: bool,
}
fn default_timeout() -> u64 {
    120
}

#[derive(Deserialize)]
struct Agent {
    worker: String,
    model: String,
    response_file: Option<PathBuf>,
    command: Option<PathBuf>,
    #[cfg(feature = "worker-agy")]
    binary: Option<PathBuf>,
}

/// How a worker CLI starts Falcon's MCP server: `falcon __mcp --root .. --agent ..`.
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
}

pub(crate) struct WorkerResult {
    pub worker: String,
    pub model: String,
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

pub(crate) fn run_worker(root: &Path, agent_name: &str, prompt: &str) -> Result<WorkerResult> {
    single_component(agent_name)?;
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let dir = root.join(&config.agents_dir).join(agent_name);
    let instructions = fs::read_to_string(dir.join("AGENTS.md"))?;
    let agent: Agent = toml::from_str(&fs::read_to_string(dir.join("agent.toml"))?)?;
    let mcp = McpServer::configured(&config, root, agent_name)?;
    let response = invoke(
        &agent,
        root,
        &dir,
        &instructions,
        prompt,
        config.worker_timeout_seconds,
        mcp.as_ref(),
    )?;
    Ok(WorkerResult {
        worker: agent.worker,
        model: agent.model,
        response,
    })
}

pub(crate) struct Response {
    pub text: String,
    pub model: Option<String>,
    pub usage: Vec<Usage>,
    pub error: Option<String>,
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
        "INSERT INTO turns (task_id, prompt, response, superseded) VALUES (?1, ?2, ?3, ?4)",
        params![task_id, prompt, response.text, superseded],
    )?;
    let turn_id = tx.last_insert_rowid();
    for usage in &response.usage {
        tx.execute("INSERT INTO ledger (task_id, turn_id, agent, worker, model, input, cache_read, cache_write, output, cache_write_reported, input_interpreted) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)", params![task_id, turn_id, agent_name, result.worker, response.model.as_deref().unwrap_or(&result.model), usage.input, usage.cache_read, usage.cache_write, usage.output, usage.cache_write_reported, usage.input_interpreted])?;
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
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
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
    tx.commit()?;
    Ok((db, path))
}

pub(crate) fn run(root: &Path, agent_name: &str, prompt: &str) -> Result<String> {
    single_component(agent_name)?;
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let agent_dir = root.join(&config.agents_dir).join(agent_name);
    let instructions = fs::read_to_string(agent_dir.join("AGENTS.md"))?;
    let agent: Agent = toml::from_str(&fs::read_to_string(agent_dir.join("agent.toml"))?)?;
    let mcp = McpServer::configured(&config, root, agent_name)?;
    let (mut db, _) = database(root)?;
    db.execute(
        "INSERT INTO tasks (agent, prompt, status) VALUES (?1, ?2, 'running')",
        params![agent_name, prompt],
    )?;
    let task_id = db.last_insert_rowid();
    let result = match invoke(
        &agent,
        root,
        &agent_dir,
        &instructions,
        prompt,
        config.worker_timeout_seconds,
        mcp.as_ref(),
    ) {
        Ok(response) => WorkerResult {
            worker: agent.worker,
            model: agent.model,
            response,
        },
        Err(error) => {
            db.execute(
                "UPDATE tasks SET status = 'failed' WHERE id = ?1",
                [task_id],
            )?;
            return Err(error);
        }
    };
    let saved: Result<()> = (|| {
        let tx = db.transaction()?;
        save_response(&tx, task_id, prompt, agent_name, &result, false)?;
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
    if let Some(error) = result.response.error {
        return Err(error.into());
    }
    Ok(result.response.text)
}

fn invoke(
    agent: &Agent,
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
        );
    }
    #[cfg(feature = "worker-claude")]
    if agent.worker == "claude" {
        return crate::worker_claude::run(&agent.model, instructions, prompt, timeout, mcp);
    }
    #[cfg(feature = "worker-codex")]
    if agent.worker == "codex" {
        return crate::worker_codex::run(
            agent.command.as_deref(),
            root,
            &agent.model,
            instructions,
            prompt,
            timeout,
            mcp,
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
