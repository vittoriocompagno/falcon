use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
#[derive(Deserialize)]
struct Config {
    database: PathBuf,
}

fn database(root: &Path) -> Result<(Connection, PathBuf)> {
    let cfg: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let path = root.join(cfg.database);
    let mut db = Connection::open(&path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA foreign_keys=ON;
      CREATE TABLE IF NOT EXISTS tasks (id INTEGER PRIMARY KEY, agent TEXT NOT NULL, prompt TEXT NOT NULL, status TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));
      CREATE TABLE IF NOT EXISTS turns (id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id), prompt TEXT NOT NULL, response TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS ledger (id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id), turn_id INTEGER NOT NULL REFERENCES turns(id), agent TEXT NOT NULL, worker TEXT NOT NULL, model TEXT NOT NULL, input INTEGER NOT NULL, cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, output INTEGER NOT NULL, ts TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));")?;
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
    tx.commit()?;
    Ok((db, path))
}

pub(crate) fn enqueue(root: &Path, agent: &str, prompt: &str) -> Result<i64> {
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

pub(crate) fn status(root: &Path) -> Result<String> {
    let (db, _) = database(root)?;
    let mut q = db.prepare("SELECT id,agent,status,attempts FROM tasks ORDER BY id")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = String::from("task\tagent\tstatus\tattempts\n");
    use std::fmt::Write;
    for row in rows {
        let (id, agent, state, attempts) = row?;
        writeln!(out, "{id}\t{agent}\t{state}\t{attempts}")?;
    }
    Ok(out)
}

pub(crate) fn daemon(root: &Path) -> Result<()> {
    let (mut db, path) = database(root)?;
    loop {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let task:Option<(i64,String,String)>=tx.query_row("SELECT id,agent,prompt FROM tasks WHERE status='queued' OR (status='running' AND lease_owner IS NOT NULL AND lease_until <= unixepoch()) ORDER BY id LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if let Some((id, agent, prompt)) = task {
            let owner = format!(
                "{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            );
            tx.execute("UPDATE tasks SET status='running', attempts=attempts+1, lease_owner=?1, lease_until=unixepoch()+3 WHERE id=?2",params![owner,id])?;
            tx.commit()?;
            let stop = Arc::new(AtomicBool::new(false));
            let heartbeat_stop = Arc::clone(&stop);
            let heartbeat_path = path.clone();
            let heartbeat_owner = owner.clone();
            let heartbeat = thread::spawn(move || {
                while !heartbeat_stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(500));
                    if heartbeat_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Ok(conn) = Connection::open(&heartbeat_path) {
                        let _=conn.execute("UPDATE tasks SET lease_until=unixepoch()+3 WHERE id=?1 AND lease_owner=?2 AND status='running' AND lease_until>unixepoch()",params![id,heartbeat_owner]);
                    }
                }
            });
            let result = crate::core::run_worker(root, &agent, &prompt);
            stop.store(true, Ordering::Release);
            let _ = heartbeat.join();
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let owned:i64=tx.query_row("SELECT count(*) FROM tasks WHERE id=?1 AND lease_owner=?2 AND status='running' AND lease_until>unixepoch()",params![id,owner],|r|r.get(0))?;
            if owned == 1 {
                match result {
                    Ok(result) => {
                        let r = result.response;
                        tx.execute(
                            "INSERT INTO turns(task_id,prompt,response) VALUES (?1,?2,?3)",
                            params![id, prompt, r.text],
                        )?;
                        let turn = tx.last_insert_rowid();
                        tx.execute("INSERT INTO ledger(task_id,turn_id,agent,worker,model,input,cache_read,cache_write,output) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![id,turn,agent,result.worker,result.model,r.input,r.cache_read,r.cache_write,r.output])?;
                        tx.execute("UPDATE tasks SET status='completed',lease_owner=NULL,lease_until=NULL WHERE id=?1",[id])?;
                    }
                    Err(error) => {
                        eprintln!("task {id}: {error}");
                        tx.execute("UPDATE tasks SET status='failed',lease_owner=NULL,lease_until=NULL WHERE id=?1",[id])?;
                    }
                }
            }
            tx.commit()?;
        } else {
            tx.commit()?;
            thread::sleep(Duration::from_millis(200));
        }
    }
}
