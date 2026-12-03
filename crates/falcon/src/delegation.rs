//! Delegation between agents (`plane` feature).
//!
//! A lead hands a brief to a specialist with the MCP tool `delegate` and ends its
//! turn. Each delegation is a row of `delegations` tied to the specialist's task in
//! the queue; the specialist's prompt is the brief alone. When that task finishes,
//! the daemon calls [`on_task_finished`], which closes the delegation with its
//! outcome and queues one new task for the lead: the wake-up.

#[cfg(feature = "mcp")]
use crate::mcp::{Context, Outcome, Tool};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
#[cfg(feature = "mcp")]
use serde::Deserialize;
#[cfg(feature = "mcp")]
use serde_json::{Value, json};
use std::{error::Error, path::Path};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Opens the Falcon database with the delegation table in place.
fn database(root: &Path) -> Result<Connection> {
    let (db, _) = crate::core::database(root)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS delegations (
           id INTEGER PRIMARY KEY,
           sender TEXT NOT NULL,
           recipient TEXT NOT NULL,
           brief TEXT NOT NULL,
           depth INTEGER NOT NULL,
           origin_task INTEGER REFERENCES tasks(id),
           task_id INTEGER NOT NULL REFERENCES tasks(id),
           status TEXT NOT NULL DEFAULT 'open',
           reply TEXT,
           outcome TEXT,
           wake_task INTEGER REFERENCES tasks(id),
           created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );
         CREATE INDEX IF NOT EXISTS delegations_task ON delegations(task_id, status);",
    )?;
    Ok(db)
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
    )?;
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

/// Closes delegation `id` and queues the wake-up task for its sender.
fn close(tx: &Transaction<'_>, id: i64, status: &str, outcome: &str) -> Result<()> {
    let (sender, recipient, brief): (String, String, String) = tx.query_row(
        "SELECT sender, recipient, brief FROM delegations WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let prompt = format!(
        "Delegation {id} to {recipient} is {status}.\n\nYour brief:\n{brief}\n\nOutcome:\n{outcome}"
    );
    tx.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES (?1, ?2, 'queued')",
        params![sender, prompt],
    )?;
    let wake = tx.last_insert_rowid();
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
#[cfg(feature = "mcp")]
const DEFAULT_MAX_DEPTH: i64 = 3;

/// The part of `falcon.toml` this module reads.
#[cfg(feature = "mcp")]
#[derive(Deserialize)]
struct File {
    plane: Option<Plane>,
}

/// `[plane]` in `falcon.toml`.
#[cfg(feature = "mcp")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plane {
    #[serde(default = "default_max_depth")]
    max_delegation_depth: i64,
}

#[cfg(feature = "mcp")]
fn default_max_depth() -> i64 {
    DEFAULT_MAX_DEPTH
}

#[cfg(feature = "mcp")]
fn max_depth(root: &Path) -> std::result::Result<i64, String> {
    let text = std::fs::read_to_string(root.join("falcon.toml"))
        .map_err(|_| "cannot read falcon.toml".to_owned())?;
    let file: File = toml::from_str(&text)
        .map_err(|e| format!("invalid [plane] section in falcon.toml: {}", e.message()))?;
    let depth = file
        .plane
        .map_or(DEFAULT_MAX_DEPTH, |plane| plane.max_delegation_depth);
    if depth < 1 {
        return Err(
            "invalid [plane] section in falcon.toml: max_delegation_depth must be at least 1"
                .into(),
        );
    }
    Ok(depth)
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
    let max = max_depth(&context.root)?;
    if crate::core::validate_agent(&context.root, to).is_err() {
        return Err(format!("unknown or invalid agent: {to}"));
    }
    let mut db = database(&context.root).map_err(internal)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(internal)?;
    let (depth, back): (i64, bool) = tx
        .query_row(
            "SELECT COALESCE(MAX(depth), 0), COALESCE(MAX(sender = ?2), 0)
             FROM delegations WHERE recipient = ?1 AND status = 'open'",
            params![caller, to],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(internal)?;
    if back {
        return Err(format!(
            "cannot delegate back to {to}: it delegated to you; use reply instead"
        ));
    }
    if depth + 1 > max {
        return Err(format!(
            "delegation depth limit reached: at most {max} levels (max_delegation_depth)"
        ));
    }
    // The caller's running task, if any: its answer waits for this delegation.
    let origin: Option<i64> = tx
        .query_row(
            "SELECT id FROM tasks WHERE agent = ?1 AND status = 'running' ORDER BY id DESC LIMIT 1",
            [caller],
            |r| r.get(0),
        )
        .optional()
        .map_err(internal)?;
    // The specialist's task and the delegation are written together, so the daemon
    // never finishes a task whose delegation does not exist yet.
    tx.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES (?1, ?2, 'queued')",
        params![to, brief],
    )
    .map_err(internal)?;
    let task = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO delegations(sender, recipient, brief, depth, origin_task, task_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![caller, to, brief, depth + 1, origin, task],
    )
    .map_err(internal)?;
    let id = tx.last_insert_rowid();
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
