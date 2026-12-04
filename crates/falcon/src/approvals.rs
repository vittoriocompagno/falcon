//! Approvals: the `ask_user` tool and `falcon approve`, `falcon deny`, `falcon approvals`.
//!
//! An agent about to do something risky calls `ask_user` and ends its turn. The
//! request is a row of `approvals` with status `pending`; it has no deadline and
//! survives daemon restarts. The user answers from the terminal; the answer is
//! stored with who gave it, how and when, and wakes the agent with one new task.
//!
//! [`decide`] and [`pending`] are the whole interface: another front end (such as
//! Telegram Yes/No buttons) calls them with its own `via` and user, and gets the
//! same records and the same wake-up.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{error::Error, path::Path};

use crate::mcp::{Context, Outcome, Tool};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Longest question `ask_user` accepts.
const MAX_QUESTION_CHARS: usize = 2_000;

/// The answer to an approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Approved,
    Denied,
}

impl Decision {
    pub(crate) fn status(self) -> &'static str {
        match self {
            Decision::Approved => "approved",
            Decision::Denied => "denied",
        }
    }
}

/// One approval request, as listed for the user.
#[derive(Debug)]
pub(crate) struct Request {
    pub id: i64,
    pub agent: String,
    pub kind: String,
    pub question: String,
    pub created_at: String,
}

/// An approval's state as a tool sees it.
/// Used by tools that act only once approved (`site_publish`).
#[cfg(feature = "sites")]
#[derive(Debug)]
pub(crate) struct State {
    pub agent: String,
    pub kind: String,
    pub payload: String,
    pub status: String,
    /// The approval already covered one action.
    pub used: bool,
}

/// An approval and its decision, as `falcon telegram` shows it.
#[cfg(feature = "telegram")]
#[derive(Debug)]
pub(crate) struct Decided {
    pub agent: String,
    pub kind: String,
    pub question: String,
    pub status: String,
    pub decided_by: Option<String>,
    pub decided_via: Option<String>,
    pub decided_at: Option<String>,
}

#[cfg(feature = "telegram")]
impl Decided {
    /// "approved by X via telegram at T", or the status alone.
    pub(crate) fn line(&self) -> String {
        match (&self.decided_by, &self.decided_via, &self.decided_at) {
            (Some(by), Some(via), Some(at)) => {
                format!("{} by {by} via {via} at {at}", self.status)
            }
            _ => self.status.clone(),
        }
    }
}

/// Opens the Falcon database with the approvals table in place.
fn database(root: &Path) -> Result<Connection> {
    let (db, _) = crate::core::database(root)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS approvals (
           id INTEGER PRIMARY KEY,
           agent TEXT NOT NULL,
           task_id INTEGER REFERENCES tasks(id),
           kind TEXT NOT NULL,
           question TEXT NOT NULL,
           payload TEXT NOT NULL DEFAULT '',
           status TEXT NOT NULL DEFAULT 'pending',
           decided_by TEXT,
           decided_via TEXT,
           decided_at TEXT,
           wake_task INTEGER REFERENCES tasks(id),
           created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         );
         CREATE INDEX IF NOT EXISTS approvals_status ON approvals(status);",
    )?;
    // Databases created before `used_at` existed.
    let has_used: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('approvals') WHERE name = 'used_at')",
        [],
        |r| r.get(0),
    )?;
    if !has_used {
        db.execute_batch("ALTER TABLE approvals ADD COLUMN used_at TEXT")?;
    }
    Ok(db)
}

/// Records a pending approval for `agent` and returns its id. `kind` names the
/// action (`ask_user` for a free question, `site_publish`, ...); `payload` is what
/// the approval is bound to, checked by the tool that later acts on it.
pub(crate) fn request(
    root: &Path,
    agent: &str,
    task: Option<i64>,
    kind: &str,
    question: &str,
    payload: &str,
) -> Result<i64> {
    let db = database(root)?;
    // Only a running task of this agent can wait for the answer.
    let task: Option<i64> = match task {
        Some(task) => db
            .query_row(
                "SELECT id FROM tasks WHERE id = ?1 AND agent = ?2 AND status = 'running'",
                params![task, agent],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };
    db.execute(
        "INSERT INTO approvals(agent, task_id, kind, question, payload) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![agent, task, kind, question, payload],
    )?;
    let id = db.last_insert_rowid();
    // A channel turn that asks answers the channel from the approval's wake-up.
    #[cfg(feature = "plane")]
    if let Some(task) = task {
        crate::channels::defer(&db, task)?;
    }
    Ok(id)
}

/// Pending approvals, oldest first.
pub(crate) fn pending(root: &Path) -> Result<Vec<Request>> {
    let db = database(root)?;
    let mut statement = db.prepare(
        "SELECT id, agent, kind, question, created_at FROM approvals
         WHERE status = 'pending' ORDER BY id",
    )?;
    let rows = statement
        .query_map([], |r| {
            Ok(Request {
                id: r.get(0)?,
                agent: r.get(1)?,
                kind: r.get(2)?,
                question: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Approval `id` with its decision, if it exists.
#[cfg(feature = "telegram")]
pub(crate) fn outcome(root: &Path, id: i64) -> Result<Option<Decided>> {
    let db = database(root)?;
    Ok(db
        .query_row(
            "SELECT agent, kind, question, status, decided_by, decided_via, decided_at
             FROM approvals WHERE id = ?1",
            [id],
            |r| {
                Ok(Decided {
                    agent: r.get(0)?,
                    kind: r.get(1)?,
                    question: r.get(2)?,
                    status: r.get(3)?,
                    decided_by: r.get(4)?,
                    decided_via: r.get(5)?,
                    decided_at: r.get(6)?,
                })
            },
        )
        .optional()?)
}

/// The state of approval `id`, if it exists.
/// Used by tools that act only once approved (`site_publish`).
#[cfg(feature = "sites")]
pub(crate) fn state(root: &Path, id: i64) -> Result<Option<State>> {
    let db = database(root)?;
    Ok(db
        .query_row(
            "SELECT agent, kind, payload, status, used_at IS NOT NULL FROM approvals WHERE id = ?1",
            [id],
            |r| {
                Ok(State {
                    agent: r.get(0)?,
                    kind: r.get(1)?,
                    payload: r.get(2)?,
                    status: r.get(3)?,
                    used: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Marks approved request `id` as used, once: false when it was already used
/// (or is not approved), so one yes covers one action.
#[cfg(feature = "sites")]
pub(crate) fn consume(root: &Path, id: i64) -> Result<bool> {
    let db = database(root)?;
    Ok(db.execute(
        "UPDATE approvals SET used_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id = ?1 AND status = 'approved' AND used_at IS NULL",
        [id],
    )? == 1)
}

/// Answers pending approval `id`: stores the decision with `by`, `via` and the
/// time, and queues the wake-up task for the agent, in one transaction. An
/// approval is answered once; a second answer is an error.
pub(crate) fn decide(
    root: &Path,
    id: i64,
    decision: Decision,
    by: &str,
    via: &str,
) -> Result<String> {
    let mut db = database(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let row: Option<(String, Option<i64>, String, String, String)> = tx
        .query_row(
            "SELECT agent, task_id, kind, question, status FROM approvals WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((agent, task, kind, question, status)) = row else {
        return Err(format!("no approval {id}").into());
    };
    if status != "pending" {
        return Err(format!("approval {id} is already {status}").into());
    }
    tx.execute(
        "UPDATE approvals SET status = ?2, decided_by = ?3, decided_via = ?4,
           decided_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id = ?1 AND status = 'pending'",
        params![id, decision.status(), by, via],
    )?;
    let at: String = tx.query_row(
        "SELECT decided_at FROM approvals WHERE id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let answer = match decision {
        Decision::Approved => "yes",
        Decision::Denied => "no",
    };
    let follow_up = match (decision, kind.as_str()) {
        (Decision::Approved, "site_publish") => format!(
            "\n\nCall site_publish again with the same dir and approval_id = {id} to publish."
        ),
        (Decision::Approved, _) => "\n\nYou may now do the action.".into(),
        (Decision::Denied, _) => "\n\nDo not do the action.".into(),
    };
    let prompt = format!(
        "Approval {id} ({kind}) is {status}: the user answered {answer} ({by} via {via}, {at}).\n\nYour question:\n{question}{follow_up}",
        status = decision.status()
    );
    tx.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES (?1, ?2, 'queued')",
        params![agent, prompt],
    )?;
    let wake = tx.last_insert_rowid();
    tx.execute(
        "UPDATE approvals SET wake_task = ?2 WHERE id = ?1",
        params![id, wake],
    )?;
    hand_over_delegations(&tx, task, wake)?;
    #[cfg(feature = "plane")]
    if let Some(task) = task {
        crate::channels::hand_over(&tx, task, wake)?;
    }
    tx.commit()?;
    Ok(format!(
        "approval {id} {}; {agent} is woken by task {wake}",
        decision.status()
    ))
}

/// Delegations the asking task was answering, still without a reply, are now
/// answered by the wake-up task, as after a delegation's own wake-up.
fn hand_over_delegations(tx: &Transaction<'_>, task: Option<i64>, wake: i64) -> Result<()> {
    let Some(task) = task else { return Ok(()) };
    let has_delegations: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'delegations')",
        [],
        |r| r.get(0),
    )?;
    if has_delegations {
        tx.execute(
            "UPDATE delegations SET task_id = ?1 WHERE status = 'open' AND reply IS NULL AND task_id = ?2",
            params![wake, task],
        )?;
    }
    Ok(())
}

/// The name of the user at the terminal, for the record.
fn terminal_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            // SAFETY: getuid has no preconditions and cannot fail.
            format!("uid {}", unsafe { libc::getuid() })
        })
}

/// `falcon approvals`, `falcon approve <id>`, `falcon deny <id>`.
pub(crate) fn command(root: &Path, command: &str, args: &[String]) -> Result<String> {
    match (command, args) {
        ("approvals", []) => {
            let pending = pending(root)?;
            if pending.is_empty() {
                return Ok("no pending approvals\n".into());
            }
            let mut out = String::from("id\tagent\tkind\tasked\tquestion\n");
            for request in pending {
                // Control characters (escape sequences, carriage returns),
                // line separators and bidirectional controls could rewrite or
                // reorder the terminal line; each becomes a space.
                let question: String = request
                    .question
                    .chars()
                    .map(|c| if unsafe_on_terminal(c) { ' ' } else { c })
                    .collect();
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{question}\n",
                    request.id, request.agent, request.kind, request.created_at
                ));
            }
            Ok(out)
        }
        ("approve" | "deny", [id]) => {
            let id: i64 = id
                .parse()
                .map_err(|_| format!("approval id must be a number, not {id:?}"))?;
            let decision = if command == "approve" {
                Decision::Approved
            } else {
                Decision::Denied
            };
            Ok(format!(
                "{}\n",
                decide(root, id, decision, &terminal_user(), "terminal")?
            ))
        }
        _ => Err("usage: falcon approvals | falcon approve <id> | falcon deny <id>".into()),
    }
}

const TOOLS: &[Tool] = &[Tool {
    name: "ask_user",
    summary: "",
    description: |_| {
        "Ask the user to approve a risky action, then end your turn. There is no deadline: Falcon wakes you with yes or no in a new task. Do not do the action before the yes."
            .into()
    },
    schema: || json!({"type":"object","properties":{"question":{"type":"string","description":"What you want to do and why, in a few lines."}},"required":["question"]}),
    call: ask_user,
    extra: false,
}];

pub(crate) fn tools() -> &'static [Tool] {
    TOOLS
}

/// Logs a storage error for the operator; the model sees a short message only.
fn internal(error: impl std::fmt::Display) -> String {
    eprintln!("falcon: approvals: {error}");
    "the approval store is unavailable".to_owned()
}

/// Asks for an approval of `kind` bound to `payload`; the tool text the model gets.
pub(crate) fn ask(
    context: &Context,
    kind: &str,
    question: &str,
    payload: &str,
) -> std::result::Result<String, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("the question must not be empty".into());
    }
    if question.chars().count() > MAX_QUESTION_CHARS {
        return Err(format!(
            "the question is longer than {MAX_QUESTION_CHARS} characters"
        ));
    }
    let id = request(
        &context.root,
        &context.agent,
        context.task,
        kind,
        question,
        payload,
    )
    .map_err(internal)?;
    Ok(format!(
        "Approval {id} requested. End your turn now: the user answers with `falcon approve {id}` or `falcon deny {id}`, and Falcon wakes you with the answer in a new task."
    ))
}

fn ask_user(context: &Context, arguments: &Value) -> Outcome {
    let question = arguments["question"]
        .as_str()
        .ok_or("missing string argument: question")?;
    ask(context, "ask_user", question, "")
}

/// Characters that change how a terminal shows the rest of a line, or hide
/// text in it: control characters, line and paragraph separators, the
/// bidirectional marks, embeddings, overrides and isolates (U+061C,
/// U+200E-U+200F, U+202A-U+202E, U+2066-U+2069), and the invisible zero-width
/// characters (U+200B-U+200D, U+2060, U+FEFF).
fn unsafe_on_terminal(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200D}'
                | '\u{2060}'
                | '\u{FEFF}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}
