//! Delegation between agents (`plane` feature).
//!
//! A lead hands a brief to a specialist with the MCP tool `delegate` and ends its
//! turn. Each delegation is a row of `delegations` tied to the specialist's task in
//! the queue; the specialist's prompt is the brief alone. When that task finishes,
//! the daemon calls [`on_task_finished`], which closes the delegation with its
//! outcome and queues one new task for the lead: the wake-up. A daemon that stops
//! between the end of a task and its wake-up catches up at its next start
//! ([`recover`]).

#[cfg(feature = "mcp")]
use crate::mcp::{Context, Outcome, Tool};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
#[cfg(feature = "mcp")]
use serde_json::{Value, json};
use std::{error::Error, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Opens the Falcon database with the delegation table in place.
pub(crate) fn database(root: &Path) -> Result<Connection> {
    let (db, _) = crate::core::database(root)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS delegations (
           id INTEGER PRIMARY KEY,
           sender TEXT NOT NULL,
           recipient TEXT NOT NULL,
           brief TEXT NOT NULL,
           depth INTEGER NOT NULL,
           origin_task INTEGER REFERENCES tasks(id),
           root_task INTEGER REFERENCES tasks(id),
           task_id INTEGER NOT NULL REFERENCES tasks(id),
           status TEXT NOT NULL DEFAULT 'open',
           reply TEXT,
           outcome TEXT,
           wake_task INTEGER REFERENCES tasks(id),
           created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );
         CREATE INDEX IF NOT EXISTS delegations_task ON delegations(task_id, status);",
    )?;
    // Databases created before `root_task` existed.
    let has_root: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('delegations') WHERE name = 'root_task')",
        [],
        |r| r.get(0),
    )?;
    if !has_root {
        db.execute_batch("ALTER TABLE delegations ADD COLUMN root_task INTEGER")?;
    }
    Ok(db)
}

/// Answers the open delegations whose task already finished: the daemon stopped
/// after the task ended and before its wake-up. Called when the daemon starts;
/// each delegation still closes once, since [`on_task_finished`] only closes open
/// ones. Returns how many tasks it looked at.
pub(crate) fn recover(root: &Path) -> Result<usize> {
    let db = database(root)?;
    let tasks: Vec<i64> = db
        .prepare(
            "SELECT DISTINCT d.task_id FROM delegations d JOIN tasks t ON t.id = d.task_id
             WHERE d.status = 'open' AND t.status IN ('completed', 'failed')
             ORDER BY d.task_id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(db);
    for task in &tasks {
        on_task_finished(root, *task)?;
    }
    Ok(tasks.len())
}

/// Closes the open delegations answered by task `task_id` and wakes their senders.
///
/// Does nothing for tasks that are not delegations or have not finished. A
/// delegation closes once: the update and the wake-up task share one transaction.
/// When the specialist delegated further during the task and has not replied, the
/// delegation waits for the specialist's own wake-up task instead.
pub(crate) fn on_task_finished(root: &Path, task_id: i64) -> Result<()> {
    let mut db = database(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let status: Option<String> = tx
        .query_row("SELECT status FROM tasks WHERE id = ?1", [task_id], |r| {
            r.get(0)
        })
        .optional()?;
    let failed = match status.as_deref() {
        Some("completed") => false,
        Some("failed") => true,
        _ => return Ok(()),
    };
    let open: Vec<(i64, Option<String>)> = tx
        .prepare("SELECT id, reply FROM delegations WHERE task_id = ?1 AND status = 'open'")?
        .query_map([task_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if open.is_empty() {
        return Ok(());
    }
    let response: Option<String> = tx
        .query_row(
            "SELECT response FROM turns WHERE task_id = ?1 AND superseded = 0 ORDER BY id DESC LIMIT 1",
            [task_id],
            |r| r.get(0),
        )
        .optional()?;
    let waiting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegations WHERE origin_task = ?1 AND status = 'open')",
        [task_id],
        |r| r.get(0),
    )? || awaiting_approval(&tx, task_id)?;
    for (id, reply) in open {
        match reply {
            Some(reply) => close(&tx, id, "completed", &reply)?,
            None if waiting && !failed => {}
            None => close(
                &tx,
                id,
                if failed { "failed" } else { "completed" },
                response
                    .as_deref()
                    .unwrap_or("The task ended without a response."),
            )?,
        }
    }
    tx.commit()?;
    Ok(())
}

/// Whether task `task_id` asked the user for an approval that is still pending:
/// its answer then comes from the approval's wake-up task.
fn awaiting_approval(tx: &Transaction<'_>, task_id: i64) -> Result<bool> {
    let has_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'approvals')",
        [],
        |r| r.get(0),
    )?;
    Ok(has_table
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE task_id = ?1 AND status = 'pending')",
            [task_id],
            |r| r.get(0),
        )?)
}

#[cfg(feature = "mcp")]
/// The task a chain of delegations started from: `task` itself unless it is the
/// task or the wake-up of a delegation, then that delegation's root.
pub(crate) fn root_task(db: &Connection, task: i64) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT COALESCE(
           (SELECT COALESCE(root_task, origin_task) FROM delegations
             WHERE task_id = ?1 OR wake_task = ?1 ORDER BY id LIMIT 1),
           ?1)",
        [task],
        |r| r.get(0),
    )
}

/// Closes delegation `id` and queues the wake-up task for its sender.
fn close(tx: &Transaction<'_>, id: i64, status: &str, outcome: &str) -> Result<()> {
    let (sender, recipient, brief, origin): (String, String, String, Option<i64>) = tx.query_row(
        "SELECT sender, recipient, brief, origin_task FROM delegations WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let prompt = format!(
        "Delegation {id} to {recipient} is {status}.\n\nYour brief:\n{brief}\n\nOutcome:\n{outcome}"
    );
    tx.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES (?1, ?2, 'queued')",
        params![sender, prompt],
    )?;
    let wake = tx.last_insert_rowid();
    // The sender's channel turn, if it was one, is answered by the wake-up.
    if let Some(origin) = origin {
        crate::channels::hand_over(tx, origin, wake)?;
    }
    tx.execute(
        "UPDATE delegations SET status = ?2, outcome = ?3, wake_task = ?4 WHERE id = ?1 AND status = 'open'",
        params![id, status, outcome, wake],
    )?;
    // Delegations the sender's task was answering, still without a reply, are now
    // answered by the wake-up task.
    tx.execute(
        "UPDATE delegations SET task_id = ?1
         WHERE status = 'open' AND reply IS NULL
           AND task_id = (SELECT origin_task FROM delegations WHERE id = ?2)",
        params![wake, id],
    )?;
    Ok(())
}

/// Default `max_delegation_depth` when `[plane]` or the key is missing.
const DEFAULT_MAX_DEPTH: i64 = 3;

/// Default `max_delegations_per_task` when `[plane]` or the key is missing.
const DEFAULT_MAX_DELEGATIONS: i64 = 5;

/// The part of `falcon.toml` this module reads.
#[derive(Deserialize)]
struct File {
    plane: Option<Plane>,
}

/// `[plane]` in `falcon.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plane {
    #[serde(default = "default_max_depth")]
    max_delegation_depth: i64,
    #[serde(default = "default_max_delegations")]
    max_delegations_per_task: i64,
}

impl Default for Plane {
    fn default() -> Self {
        Self {
            max_delegation_depth: DEFAULT_MAX_DEPTH,
            max_delegations_per_task: DEFAULT_MAX_DELEGATIONS,
        }
    }
}

pub(crate) fn default_max_depth() -> i64 {
    DEFAULT_MAX_DEPTH
}

pub(crate) fn default_max_delegations() -> i64 {
    DEFAULT_MAX_DELEGATIONS
}

pub(crate) fn check_config(text: &str) -> bool {
    parse_limits(text).is_ok()
}

#[cfg(feature = "mcp")]
fn limits(root: &Path) -> std::result::Result<Plane, String> {
    let text = std::fs::read_to_string(root.join("falcon.toml"))
        .map_err(|_| "cannot read falcon.toml".to_owned())?;
    parse_limits(&text)
}

/// The `[plane]` limits, checked: both at least 1.
fn parse_limits(text: &str) -> std::result::Result<Plane, String> {
    let file: File = toml::from_str(text)
        .map_err(|e| format!("invalid [plane] section in falcon.toml: {}", e.message()))?;
    let plane = file.plane.unwrap_or_default();
    for (key, value) in [
        ("max_delegation_depth", plane.max_delegation_depth),
        ("max_delegations_per_task", plane.max_delegations_per_task),
    ] {
        if value < 1 {
            return Err(format!(
                "invalid [plane] section in falcon.toml: {key} must be at least 1"
            ));
        }
    }
    Ok(plane)
}

#[cfg(feature = "mcp")]
const TOOLS: &[Tool] = &[
    Tool {
        name: "delegate",
        summary: "",
        description: |_| {
            "Hand a brief to another agent, then end your turn: Falcon wakes you with the outcome."
                .into()
        },
        schema: || json!({"type":"object","properties":{"to":{"type":"string"},"brief":{"type":"string"}},"required":["to","brief"]}),
        call: delegate,
        extra: false,
    },
    Tool {
        name: "reply",
        summary: "",
        description: |_| {
            "Answer a delegation addressed to you; the sender gets it when your turn ends.".into()
        },
        schema: || json!({"type":"object","properties":{"delegation_id":{"type":"integer"},"text":{"type":"string"}},"required":["delegation_id","text"]}),
        call: reply,
        extra: false,
    },
    Tool {
        name: "task_status",
        summary: "",
        description: |_| "Status and outcome of a delegation you sent or received.".into(),
        schema: || json!({"type":"object","properties":{"delegation_id":{"type":"integer"}},"required":["delegation_id"]}),
        call: task_status,
        extra: false,
    },
];

#[cfg(feature = "mcp")]
pub(crate) fn tools() -> &'static [Tool] {
    TOOLS
}

#[cfg(feature = "mcp")]
fn text<'a>(arguments: &'a Value, name: &str) -> std::result::Result<&'a str, String> {
    arguments[name]
        .as_str()
        .ok_or_else(|| format!("missing string argument: {name}"))
}

/// `delegation_id` as a JSON integer or a string of digits.
#[cfg(feature = "mcp")]
fn delegation_id(arguments: &Value) -> std::result::Result<i64, String> {
    let value = &arguments["delegation_id"];
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
        .ok_or_else(|| "missing integer argument: delegation_id".to_owned())
}

/// Logs a storage error for the operator; the model sees a short message only.
#[cfg(feature = "mcp")]
fn internal(error: impl std::fmt::Display) -> String {
    eprintln!("falcon: delegation: {error}");
    "the delegation store is unavailable".to_owned()
}

#[cfg(feature = "mcp")]
fn delegate(context: &Context, arguments: &Value) -> Outcome {
    let to = text(arguments, "to")?;
    let brief = text(arguments, "brief")?;
    let caller = context.agent.as_str();
    if to == caller {
        return Err("cannot delegate to yourself".into());
    }
    if brief.trim().is_empty() {
        return Err("the brief must not be empty".into());
    }
    let limits = limits(&context.root)?;
    let max = limits.max_delegation_depth;
    if crate::core::validate_agent(&context.root, to).is_err() {
        return Err(format!("unknown or invalid agent: {to}"));
    }
    let mut db = database(&context.root).map_err(internal)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    let depth: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(depth), 0) FROM delegations WHERE recipient = ?1 AND status = 'open'",
            [caller],
            |r| r.get(0),
        )
        .map_err(internal)?;
    // Every agent above the caller in a chain of open delegations: delegating to
    // one of them would send the work back up instead of answering it.
    let back: bool = tx
        .query_row(
            "WITH RECURSIVE up(agent) AS (
               SELECT sender FROM delegations WHERE recipient = ?1 AND status = 'open'
               UNION
               SELECT d.sender FROM delegations d JOIN up ON d.recipient = up.agent
                WHERE d.status = 'open'
             )
             SELECT EXISTS(SELECT 1 FROM up WHERE agent = ?2)",
            params![caller, to],
            |r| r.get(0),
        )
        .map_err(internal)?;
    if back {
        return Err(format!(
            "cannot delegate back to {to}: it is waiting, directly or through other agents, \
             for a delegation you are answering; use reply instead"
        ));
    }
    if depth + 1 > max {
        return Err(format!(
            "delegation depth limit reached: at most {max} levels (max_delegation_depth)"
        ));
    }
    // The caller's current task: the one the worker named with `--task`, when it is
    // a running task of the caller; otherwise its most recent running task, if any.
    // Its answer waits for this delegation.
    let named: Option<i64> = match context.task {
        Some(task) => tx
            .query_row(
                "SELECT id FROM tasks WHERE id = ?1 AND agent = ?2 AND status = 'running'",
                params![task, caller],
                |r| r.get(0),
            )
            .optional()
            .map_err(internal)?,
        None => None,
    };
    let origin: Option<i64> = match named {
        Some(task) => Some(task),
        None => tx
            .query_row(
                "SELECT id FROM tasks WHERE agent = ?1 AND status = 'running' ORDER BY id DESC LIMIT 1",
                [caller],
                |r| r.get(0),
            )
            .optional()
            .map_err(internal)?,
    };
    // The task the whole exchange started from: wake-ups and sub-delegations count
    // against the cap of the task that began it.
    let root_task: Option<i64> = match origin {
        Some(task) => Some(root_task(&tx, task).map_err(internal)?),
        None => None,
    };
    if let Some(task) = root_task {
        let count: i64 = tx
            .query_row(
                "SELECT count(*) FROM delegations WHERE root_task = ?1",
                [task],
                |r| r.get(0),
            )
            .map_err(internal)?;
        if count >= limits.max_delegations_per_task {
            return Err(format!(
                "delegation limit reached: at most {} delegations for one task, \
                 counting wake-ups and sub-delegations (max_delegations_per_task); \
                 finish the work yourself or reply with what you have",
                limits.max_delegations_per_task
            ));
        }
    }
    // The specialist's task and the delegation are written together, so the daemon
    // never finishes a task whose delegation does not exist yet.
    tx.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES (?1, ?2, 'queued')",
        params![to, brief],
    )
    .map_err(internal)?;
    let task = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO delegations(sender, recipient, brief, depth, origin_task, root_task, task_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![caller, to, brief, depth + 1, origin, root_task, task],
    )
    .map_err(internal)?;
    let id = tx.last_insert_rowid();
    // A channel turn that delegates answers the channel from its wake-up.
    if let Some(task) = origin {
        crate::channels::defer(&tx, task).map_err(internal)?;
    }
    tx.commit().map_err(internal)?;
    Ok(format!(
        "Delegation {id} queued for {to}. End your turn now: Falcon wakes you with the outcome in a new task."
    ))
}

#[cfg(feature = "mcp")]
fn reply(context: &Context, arguments: &Value) -> Outcome {
    let id = delegation_id(arguments)?;
    let answer = text(arguments, "text")?;
    let db = database(&context.root).map_err(internal)?;
    let changed = db
        .execute(
            "UPDATE delegations SET reply = ?3 WHERE id = ?1 AND recipient = ?2 AND status = 'open'",
            params![id, context.agent, answer],
        )
        .map_err(internal)?;
    if changed == 0 {
        return Err(format!("no open delegation {id} addressed to you"));
    }
    Ok(format!(
        "Reply saved on delegation {id}; the sender gets it when your turn ends."
    ))
}

#[cfg(feature = "mcp")]
fn task_status(context: &Context, arguments: &Value) -> Outcome {
    let id = delegation_id(arguments)?;
    let db = database(&context.root).map_err(internal)?;
    db.query_row(
        "SELECT sender, recipient, status, depth, reply, outcome FROM delegations
         WHERE id = ?1 AND (sender = ?2 OR recipient = ?2)",
        params![id, context.agent],
        |r| {
            let (sender, recipient, status, depth): (String, String, String, i64) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let mut out =
                format!("Delegation {id}: {sender} -> {recipient}, {status}, depth {depth}.");
            match (
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(4)?,
            ) {
                (Some(outcome), _) => out.push_str(&format!("\nOutcome:\n{outcome}")),
                (None, Some(reply)) => {
                    out.push_str(&format!("\nReply, sent when the turn ends:\n{reply}"))
                }
                (None, None) => {}
            }
            Ok(out)
        },
    )
    .optional()
    .map_err(internal)?
    .ok_or_else(|| format!("no delegation {id} visible to you"))
}
