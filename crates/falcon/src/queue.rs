use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct QueueConfig {
    #[serde(default)]
    mcp: bool,
    #[serde(default = "default_lease")]
    lease_seconds: u64,
    #[serde(default = "default_attempts")]
    max_attempts: u32,
}
pub(crate) fn default_lease() -> u64 {
    45
}
pub(crate) fn default_attempts() -> u32 {
    3
}
fn database(root: &Path) -> Result<(Connection, PathBuf)> {
    let (mut db, path) = crate::core::database(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (name, definition) in [
        ("attempts", "INTEGER NOT NULL DEFAULT 0"),
        ("lease_owner", "TEXT"),
        ("lease_until", "INTEGER"),
    ] {
        let exists = {
            let mut statement = tx.prepare("PRAGMA table_info(tasks)")?;
            let names = statement.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for item in names {
                if item? == name {
                    found = true;
                }
            }
            found
        };
        if !exists {
            tx.execute_batch(&format!("ALTER TABLE tasks ADD COLUMN {name} {definition}"))?;
        }
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS daemon_notices (pid INTEGER PRIMARY KEY, notice TEXT NOT NULL, until INTEGER NOT NULL)",
    )?;
    tx.commit()?;
    Ok((db, path))
}

pub(crate) fn enqueue(root: &Path, agent: &str, prompt: &str) -> Result<i64> {
    crate::core::validate_agent(root, agent)?;
    let mut parts = Path::new(agent).components();
    if !matches!(parts.next(), Some(std::path::Component::Normal(_))) || parts.next().is_some() {
        return Err("invalid agent name".into());
    }
    let (db, _) = database(root)?;
    db.execute(
        "INSERT INTO tasks(agent,prompt,status) VALUES (?1,?2,'queued')",
        params![agent, prompt],
    )?;
    Ok(db.last_insert_rowid())
}

/// One line per task: the worker of its latest turn and the workers it left because
/// their quota was exhausted.
pub(crate) fn status(root: &Path) -> Result<String> {
    let (db, _) = database(root)?;
    let config: QueueConfig = toml::from_str(&std::fs::read_to_string(root.join("falcon.toml"))?)?;
    let mut q = db.prepare(
        "SELECT t.id, t.agent, t.status, t.attempts,
           (SELECT worker || '/' || model || CASE WHEN ?1 = 1 THEN CASE mcp_enabled WHEN 0 THEN ' mcp off' WHEN 1 THEN ' mcp on' ELSE '' END ELSE '' END FROM turns
              WHERE task_id = t.id AND superseded = 0 AND worker IS NOT NULL
              ORDER BY id DESC LIMIT 1),
           (SELECT group_concat(worker || '/' || model || ' quota', ', ') FROM
              (SELECT worker, model FROM turns
                 WHERE task_id = t.id AND superseded = 0 AND quota_exhausted = 1
                 ORDER BY id)),
           EXISTS(SELECT 1 FROM turns WHERE task_id = t.id AND overage = 1)
         FROM tasks t ORDER BY t.id",
    )?;
    let rows = q.query_map([config.mcp], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, bool>(6)?,
        ))
    })?;
    let mut out = String::from("task\tagent\tstatus\tattempts\tworker\tfailover\toverage\n");
    use std::fmt::Write;
    for row in rows {
        let (id, agent, state, attempts, worker, failover, overage) = row?;
        let worker = worker.as_deref().unwrap_or("-");
        let failover = failover.as_deref().unwrap_or("-");
        let overage = if overage { "overage" } else { "-" };
        writeln!(
            out,
            "{id}\t{agent}\t{state}\t{attempts}\t{worker}\t{failover}\t{overage}"
        )?;
    }
    for (name, error) in crate::core::invalid_agents(root)? {
        writeln!(out, "agent {name} invalid: {error}")?;
    }
    let mut notices = db.prepare(
        "SELECT pid, notice FROM daemon_notices WHERE until >= unixepoch() ORDER BY pid",
    )?;
    for notice in notices.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (pid, notice) = notice?;
        writeln!(out, "daemon {pid}: {notice}")?;
    }
    #[cfg(feature = "worker-loop")]
    for (name, model) in crate::worker_loop::idle_compaction(root)? {
        writeln!(
            out,
            "agent {name} idle compaction on: summaries are paid requests to loop/{model}"
        )?;
    }
    Ok(out)
}

/// Wakes the senders of the delegations answered by the given finished tasks.
#[cfg(feature = "plane")]
fn wake_delegations(root: &Path, tasks: &[i64]) {
    for id in tasks {
        if let Err(error) = crate::delegation::on_task_finished(root, *id) {
            eprintln!("falcon: task {id}: delegation wake-up failed: {error}");
        }
        if let Err(error) = crate::channels::on_task_finished(root, *id) {
            eprintln!("falcon: task {id}: channel post failed: {error}");
        }
    }
}

pub(crate) fn daemon(root: &Path) -> Result<()> {
    let invalid = crate::core::invalid_agents(root)?;
    for (name, error) in invalid {
        eprintln!("agent {name} invalid: {error}");
    }
    let config: QueueConfig = toml::from_str(&std::fs::read_to_string(root.join("falcon.toml"))?)?;
    let lease = config.lease_seconds;
    if !(1..=3600).contains(&lease) {
        return Err("lease_seconds must be between 1 and 3600".into());
    }
    if config.max_attempts == 0 {
        return Err("max_attempts must be at least 1".into());
    }
    let (mut db, path) = database(root)?;
    #[cfg(feature = "worker-loop")]
    for (name, model) in crate::worker_loop::idle_compaction(root)? {
        eprintln!(
            "falcon: idle compaction enabled for agent {name}: idle sessions are summarized by paid requests to loop/{model}"
        );
    }
    // Delegations whose task finished while no daemon could wake their sender.
    #[cfg(feature = "plane")]
    if let Err(error) = crate::delegation::recover(root) {
        eprintln!("falcon: delegation recovery failed: {error}");
    }
    crate::routines::start(root, &path)?;
    #[cfg(feature = "worker-loop")]
    let mut next_compaction = std::time::Instant::now();
    loop {
        #[cfg(feature = "worker-loop")]
        if std::time::Instant::now() >= next_compaction {
            let compact_root = root.to_path_buf();
            thread::spawn(move || {
                if let Err(error) = crate::worker_loop::compact(&compact_root) {
                    eprintln!("falcon: idle compaction: {error}");
                }
            });
            next_compaction = std::time::Instant::now() + Duration::from_secs(60);
        }
        let pending: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE status='queued' OR (status='running' AND lease_owner IS NOT NULL AND lease_until <= unixepoch()))", [], |r|r.get(0))?;
        if !pending {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Tasks the attempt cap gives up on; their delegations still need a wake-up.
        #[cfg(feature = "plane")]
        let exhausted: Vec<i64> = tx
            .prepare("SELECT id FROM tasks WHERE attempts >= ?1 AND (status='queued' OR (status='running' AND lease_owner IS NOT NULL AND lease_until <= unixepoch()))")?
            .query_map([config.max_attempts], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute("UPDATE tasks SET status='failed',lease_owner=NULL,lease_until=NULL WHERE attempts >= ?1 AND (status='queued' OR (status='running' AND lease_owner IS NOT NULL AND lease_until <= unixepoch()))",[config.max_attempts])?;
        let task:Option<(i64,String,String)>=tx.query_row("SELECT id,agent,prompt FROM tasks WHERE status='queued' OR (status='running' AND lease_owner IS NOT NULL AND lease_until <= unixepoch()) ORDER BY id LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some((id, agent, prompt)) = task {
            let owner = format!(
                "{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            );
            tx.execute("UPDATE tasks SET status='running', attempts=attempts+1, lease_owner=?1, lease_until=unixepoch()+?3 WHERE id=?2",params![owner,id,lease as i64])?;
            tx.commit()?;
            #[cfg(feature = "plane")]
            wake_delegations(root, &exhausted);
            let (stop, heartbeat_stop) = mpsc::channel::<()>();
            let heartbeat_path = path.clone();
            let heartbeat_owner = owner.clone();
            let heartbeat = thread::spawn(move || {
                while heartbeat_stop
                    .recv_timeout(Duration::from_millis((lease * 1000 / 3).clamp(200, 5000)))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    if let Ok(conn) = Connection::open(&heartbeat_path) {
                        let _=conn.execute("UPDATE tasks SET lease_until=unixepoch()+?3 WHERE id=?1 AND lease_owner=?2 AND status='running'",params![id,heartbeat_owner,lease as i64]);
                    }
                }
            });
            let chain = crate::core::run_worker(root, &agent, &prompt, id);
            let _ = stop.send(());
            let _ = heartbeat.join();
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            // An expired lease that nobody else claimed is still ours: the result counts.
            let owned: i64 = tx.query_row(
                "SELECT count(*) FROM tasks WHERE id=?1 AND lease_owner=?2 AND status='running'",
                params![id, owner],
                |r| r.get(0),
            )?;
            for result in &chain.results {
                crate::core::save_response(&tx, id, &prompt, &agent, result, owned != 1)?;
            }
            if owned != 1 {
                eprintln!("task {id}: attempt lost its lease; usage saved");
            } else if let Some(error) = &chain.error {
                eprintln!("task {id}: {error}");
                tx.execute(
                    "UPDATE tasks SET status='failed',lease_owner=NULL,lease_until=NULL WHERE id=?1",
                    [id],
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks SET lease_owner=NULL,lease_until=NULL WHERE id=?1",
                    [id],
                )?;
            }
            tx.commit()?;
            #[cfg(feature = "plane")]
            wake_delegations(root, &[id]);
        } else {
            tx.commit()?;
            #[cfg(feature = "plane")]
            wake_delegations(root, &exhausted);
            thread::sleep(Duration::from_millis(200));
        }
    }
}
