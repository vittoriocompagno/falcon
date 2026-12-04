//! What `falcon telegram` sends without being asked: approval requests with
//! Yes/No buttons, alerts (a failed task, a worker out of quota, an agent that
//! spends far more than usual) and the reports routines queue.
//!
//! A button press decides an approval through `approvals::decide`, the same
//! path as `falcon approve`, so the decision is stored once with who, how and
//! when, and the agent is woken once. Button data carries an HMAC keyed by a
//! random secret kept in the database and bound to the chat, the approval and
//! the answer; the press must also come from an allowed user, in the chat and
//! on the message Falcon sent for that approval.
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::{error::Error, io::Read, sync::Arc, time::Duration};
use teloxide::{
    RequestError,
    prelude::*,
    types::{
        CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ThreadId,
    },
};

use super::{Route, Shared};
use crate::approvals::{self, Decision};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Notifications sent per tick; the rest wait for the next one.
const BATCH: i64 = 20;
/// Send attempts before a notification is given up.
const MAX_ATTEMPTS: i64 = 20;
/// Hexadecimal digits of the HMAC kept in button data (64 bits).
const SIGNATURE_CHARS: usize = 16;
/// How long one Telegram call of a tick may take.
const CALL_LIMIT: Duration = Duration::from_secs(20);

/// `[telegram.notify]`: where approvals, alerts and reports go.
#[derive(Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub chat_id: i64,
    pub thread_id: Option<i32>,
}

/// Alert thresholds from `[telegram]`.
#[derive(Clone, Copy)]
pub(super) struct Alerts {
    /// Alert when today's tokens exceed this many times the daily average of
    /// the previous seven days.
    pub spend_factor: f64,
    /// ... and are at least this many.
    pub spend_min_tokens: u64,
}

pub(super) fn default_spend_factor() -> f64 {
    3.0
}

pub(super) fn default_spend_min_tokens() -> u64 {
    100_000
}

/// Tables, the button secret, and the alert baseline: history from before
/// the first start is not replayed as alerts.
pub(super) fn prepare(db: &Connection) -> Result<[u8; 32]> {
    db.execute_batch(crate::routines::NOTIFICATIONS)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS telegram_approvals (
           approval_id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL, thread_id INTEGER,
           message_id INTEGER, shown TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS telegram_secret (id INTEGER PRIMARY KEY CHECK(id=1), secret BLOB NOT NULL);
         CREATE TABLE IF NOT EXISTS telegram_tasks (task_id INTEGER PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS telegram_watch (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
         INSERT OR IGNORE INTO telegram_watch SELECT 'task', coalesce(max(id),0) FROM tasks;
         INSERT OR IGNORE INTO telegram_watch SELECT 'turn', coalesce(max(id),0) FROM turns;",
    )?;
    let stored: Option<Vec<u8>> = db
        .query_row("SELECT secret FROM telegram_secret WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    let secret = match stored {
        Some(secret) => secret,
        None => {
            let mut fresh = vec![0u8; 32];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut fresh)?;
            db.execute(
                "INSERT OR IGNORE INTO telegram_secret VALUES(1, ?1)",
                [&fresh],
            )?;
            db.query_row("SELECT secret FROM telegram_secret WHERE id=1", [], |r| {
                r.get(0)
            })?
        }
    };
    secret
        .try_into()
        .map_err(|_| "telegram button secret is damaged".into())
}

/// One round: approvals out and up to date, new alerts queued, queued
/// notifications sent. Errors are logged; the bot keeps running.
pub(super) async fn tick(shared: &Arc<Shared>) {
    if let Err(error) = approvals_out(shared).await {
        eprintln!(
            "falcon: telegram approvals: {}",
            shared.redact(&error.to_string())
        );
    }
    if let Err(error) = queue_alerts(shared) {
        eprintln!("falcon: telegram alerts: {error}");
    }
    if let Err(error) = send_notifications(shared).await {
        eprintln!(
            "falcon: telegram notifications: {}",
            shared.redact(&error.to_string())
        );
    }
}

fn with_thread<R>(request: R, thread: Option<i32>, set: impl FnOnce(R, ThreadId) -> R) -> R {
    match thread {
        Some(thread) => set(request, ThreadId(MessageId(thread))),
        None => request,
    }
}

/// Sends new pending approvals with buttons and updates the messages of
/// approvals decided elsewhere (the terminal), so no button stays live.
async fn approvals_out(shared: &Arc<Shared>) -> Result<()> {
    let route = shared.notify;
    for request in approvals::pending(&shared.root)? {
        let known: bool = shared.db()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM telegram_approvals WHERE approval_id=?1)",
            [request.id],
            |r| r.get(0),
        )?;
        if known {
            continue;
        }
        let text = approval_text(
            request.id,
            &request.kind,
            &request.agent,
            &request.question,
            None,
        );
        let keyboard = InlineKeyboardMarkup::new([[
            InlineKeyboardButton::callback("Yes", button(shared, route.0, request.id, 'y')),
            InlineKeyboardButton::callback("No", button(shared, route.0, request.id, 'n')),
        ]]);
        let message = with_thread(
            shared.bot.send_message(ChatId(route.0), text),
            route.1,
            |r, t| r.message_thread_id(t),
        )
        .reply_markup(keyboard);
        let (message_id, shown) = match tokio::time::timeout(CALL_LIMIT, message.send()).await {
            Ok(Ok(sent)) => (Some(sent.id.0), "pending"),
            Ok(Err(error)) if super::definitive(&error) => {
                eprintln!(
                    "falcon: telegram: approval {} not sent: {}",
                    request.id,
                    super::describe(&error)
                );
                (None, "failed")
            }
            Ok(Err(error)) => return Err(super::describe(&error).into()),
            Err(_) => return Err("timeout sending an approval".into()),
        };
        shared.db()?.execute(
            "INSERT OR IGNORE INTO telegram_approvals VALUES(?1,?2,?3,?4,?5)",
            params![request.id, route.0, route.1, message_id, shown],
        )?;
    }
    let shown: Vec<i64> = shared
        .db()?
        .prepare("SELECT approval_id FROM telegram_approvals WHERE shown='pending'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in shown {
        refresh(shared, id).await?;
    }
    Ok(())
}

/// Shows the outcome of approval `id` on its message once it is decided,
/// without buttons.
async fn refresh(shared: &Shared, id: i64) -> Result<()> {
    let Some(outcome) = approvals::outcome(&shared.root, id)? else {
        return Ok(());
    };
    if outcome.status == "pending" {
        return Ok(());
    }
    let row: Option<(i64, Option<i32>)> = shared
        .db()?
        .query_row(
            "SELECT chat_id, message_id FROM telegram_approvals WHERE approval_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((chat, Some(message))) = row else {
        return Ok(());
    };
    let text = approval_text(
        id,
        &outcome.kind,
        &outcome.agent,
        &outcome.question,
        Some(&outcome.line()),
    );
    let request = shared
        .bot
        .edit_message_text(ChatId(chat), MessageId(message), text);
    match tokio::time::timeout(CALL_LIMIT, request.send()).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) if super::definitive(&error) => {
            // Already edited, or deleted by the user: nothing to update.
            eprintln!(
                "falcon: telegram: approval {id} message not updated: {}",
                super::describe(&error)
            );
        }
        Ok(Err(error)) => return Err(super::describe(&error).into()),
        Err(_) => return Err("timeout updating an approval".into()),
    }
    shared.db()?.execute(
        "UPDATE telegram_approvals SET shown=?2 WHERE approval_id=?1",
        params![id, outcome.status],
    )?;
    Ok(())
}

/// Handles a button press: answers it (Telegram shows the text briefly) and,
/// when it decided or found the approval decided, updates the message.
pub(super) async fn press(shared: &Arc<Shared>, query: CallbackQuery) {
    let (reply, decided) = match decide_from(shared, &query) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("falcon: telegram button: {error}");
            ("Falcon could not record the answer.".to_owned(), None)
        }
    };
    let answer = shared.bot.answer_callback_query(query.id).text(reply);
    if let Ok(Err(error)) = tokio::time::timeout(CALL_LIMIT, answer.send()).await {
        eprintln!(
            "falcon: telegram button answer: {}",
            super::describe(&error)
        );
    }
    if let Some(id) = decided
        && let Err(error) = refresh(shared, id).await
    {
        eprintln!(
            "falcon: telegram approval {id}: {}",
            shared.redact(&error.to_string())
        );
    }
}

/// Checks a press and decides; returns the text for the user and the
/// approval whose message must show the outcome.
fn decide_from(shared: &Shared, query: &CallbackQuery) -> Result<(String, Option<i64>)> {
    let refused = || Ok(("This button is not valid.".to_owned(), None));
    if !shared.allowed_users.contains(&query.from.id.0) {
        return Ok(("You are not allowed to answer.".to_owned(), None));
    }
    let (Some(data), Some(message)) = (query.data.as_deref(), query.message.as_ref()) else {
        return refused();
    };
    let Some((id, answer, signature)) = parse_button(data) else {
        return refused();
    };
    let chat = message.chat().id.0;
    if !same(signature, &sign(&shared.secret, chat, id, answer)) {
        return refused();
    }
    let sent: Option<(i64, Option<i32>)> = shared
        .db()?
        .query_row(
            "SELECT chat_id, message_id FROM telegram_approvals WHERE approval_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if sent != Some((chat, Some(message.id().0))) {
        return refused();
    }
    let decision = if answer == 'y' {
        Decision::Approved
    } else {
        Decision::Denied
    };
    let by = match &query.from.username {
        Some(name) => format!("telegram:{} (@{name})", query.from.id.0),
        None => format!("telegram:{}", query.from.id.0),
    };
    match approvals::decide(&shared.root, id, decision, &by, "telegram") {
        Ok(_) => Ok((format!("Approval {id} {}.", decision.status()), Some(id))),
        Err(_) => {
            // Decided before (terminal, another press): show it, change nothing.
            let line = approvals::outcome(&shared.root, id)?
                .map(|o| o.line())
                .unwrap_or_else(|| "unknown".into());
            Ok((format!("Already decided: {line}"), Some(id)))
        }
    }
}

fn button(shared: &Shared, chat: i64, id: i64, answer: char) -> String {
    format!("a:{id}:{answer}:{}", sign(&shared.secret, chat, id, answer))
}

fn parse_button(data: &str) -> Option<(i64, char, &str)> {
    let mut parts = data.split(':');
    let (Some("a"), Some(id), Some(answer), Some(signature), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    let answer = match answer {
        "y" => 'y',
        "n" => 'n',
        _ => return None,
    };
    Some((id.parse().ok()?, answer, signature))
}

/// HMAC-SHA256 of the chat, approval and answer, cut to 64 bits.
fn sign(secret: &[u8; 32], chat: i64, id: i64, answer: char) -> String {
    use sha2::{Digest, Sha256};
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(secret);
    let pad = |byte: u8| key.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(format!("falcon-approval:{chat}:{id}:{answer}"))
        .finalize();
    let outer = Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize();
    outer.iter().map(|b| format!("{b:02x}")).collect::<String>()[..SIGNATURE_CHARS].to_owned()
}

/// Compares without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// A question as plain text: control, bidirectional and zero-width
/// characters (which could disguise what is approved) become spaces.
/// The approval message: header, question and, once decided, the outcome,
/// within Telegram's 4096 UTF-16 units. A long question is cut (with "…") so
/// the outcome always fits when the message is edited.
fn approval_text(
    id: i64,
    kind: &str,
    agent: &str,
    question: &str,
    outcome: Option<&str>,
) -> String {
    let head = format!("Approval {id} ({kind}) from {agent}:\n\n");
    let tail = outcome.map(|o| format!("\n\n{o}")).unwrap_or_default();
    let units = |text: &str| text.encode_utf16().count();
    let question = clean(question);
    let room = super::MESSAGE_LIMIT.saturating_sub(units(&head) + units(&tail));
    let question = if units(&question) <= room {
        question
    } else {
        format!("{}…", super::truncate(&question, room.saturating_sub(1)))
    };
    format!("{head}{question}{tail}")
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            let hidden = (c.is_control() && c != '\n')
                || matches!(
                    c,
                    '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2060}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                );
            if hidden { ' ' } else { c }
        })
        .collect()
}

/// Queues alerts not queued yet: failed tasks not started from Telegram (those
/// already got an answer in their chat), turns that hit a quota, and agents
/// whose tokens today exceed the threshold.
fn queue_alerts(shared: &Shared) -> Result<()> {
    let db = shared.db()?;
    let base = |name: &str| -> rusqlite::Result<i64> {
        db.query_row(
            "SELECT value FROM telegram_watch WHERE name=?1",
            [name],
            |r| r.get(0),
        )
    };
    let (task_base, turn_base) = (base("task")?, base("turn")?);
    db.execute(
        "INSERT OR IGNORE INTO notifications(key, text)
         SELECT 'failed:' || id, 'Falcon: task ' || id || ' of agent ' || agent || ' failed. See falcon status and the local log.'
         FROM tasks WHERE status='failed' AND id > ?1
           AND id NOT IN (SELECT task_id FROM telegram_tasks)",
        [task_base],
    )?;
    db.execute(
        "INSERT OR IGNORE INTO notifications(key, text)
         SELECT 'quota:' || turns.id, 'Falcon: agent ' || tasks.agent || ': worker '
                || coalesce(turns.worker,'?') || ' (' || coalesce(turns.model,'?') || ') reached its quota in task '
                || tasks.id || '. Falcon moves to the next failover worker if the agent has one.'
         FROM turns JOIN tasks ON tasks.id = turns.task_id
         WHERE turns.quota_exhausted = 1 AND turns.id > ?1",
        [turn_base],
    )?;
    let mut statement = db.prepare(
        "SELECT agent, date('now'),
                sum(CASE WHEN ts >= date('now') THEN input + cache_write + output ELSE 0 END),
                sum(CASE WHEN ts < date('now') THEN input + cache_write + output ELSE 0 END) / 7.0
         FROM ledger WHERE ts >= date('now', '-7 days')
         GROUP BY agent",
    )?;
    let rows = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let Alerts {
        spend_factor,
        spend_min_tokens,
    } = shared.alerts;
    for (agent, day, today, average) in rows {
        if u64::try_from(today).unwrap_or(0) >= spend_min_tokens
            && today as f64 > spend_factor * average
        {
            db.execute(
                "INSERT OR IGNORE INTO notifications(key, text) VALUES(?1, ?2)",
                params![
                    format!("spend:{agent}:{day}"),
                    format!(
                        "Falcon: agent {agent} used {today} tokens today (UTC; input, cache write and output), more than {spend_factor} times its daily average of the last 7 days ({average:.0})."
                    )
                ],
            )?;
        }
    }
    Ok(())
}

/// Sends queued notifications to the notify chat, oldest first, each once.
async fn send_notifications(shared: &Shared) -> Result<()> {
    let rows: Vec<(i64, String, i64)> = shared
        .db()?
        .prepare(
            "SELECT id, text, attempts FROM notifications
             WHERE sent_at IS NULL AND failed IS NULL ORDER BY id LIMIT ?1",
        )?
        .query_map([BATCH], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let route: Route = shared.notify;
    for (id, text, attempts) in rows {
        let text: String = text.chars().take(super::MESSAGE_LIMIT / 2).collect();
        let request = with_thread(
            shared.bot.send_message(ChatId(route.0), text),
            route.1,
            |r, t| r.message_thread_id(t),
        );
        let result = tokio::time::timeout(CALL_LIMIT, request.send()).await;
        let db = shared.db()?;
        match result {
            Ok(Ok(_)) => {
                db.execute(
                    "UPDATE notifications SET sent_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",
                    [id],
                )?;
            }
            Ok(Err(error)) => {
                give_up_or_count(&db, id, attempts, &error)?;
                if !super::definitive(&error) {
                    return Ok(());
                }
            }
            Err(_) => {
                db.execute(
                    "UPDATE notifications SET attempts=attempts+1 WHERE id=?1",
                    [id],
                )?;
                return Ok(());
            }
        }
    }
    Ok(())
}

fn give_up_or_count(db: &Connection, id: i64, attempts: i64, error: &RequestError) -> Result<()> {
    let reason = super::describe(error);
    if super::definitive(error) || attempts + 1 >= MAX_ATTEMPTS {
        eprintln!("falcon: telegram: notification {id} not sent: {reason}");
        db.execute(
            "UPDATE notifications SET failed=?2, attempts=attempts+1 WHERE id=?1",
            params![id, reason],
        )?;
    } else {
        db.execute(
            "UPDATE notifications SET attempts=attempts+1 WHERE id=?1",
            [id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_hmac_sha256() {
        // RFC 4231-style check: HMAC-SHA256 with a 32-byte key of 0x0b.
        let key = [0x0b; 32];
        let full = {
            use sha2::{Digest, Sha256};
            let mut k = [0u8; 64];
            k[..32].copy_from_slice(&key);
            let inner = Sha256::new()
                .chain_update(k.map(|b| b ^ 0x36))
                .chain_update("falcon-approval:1:2:y")
                .finalize();
            Sha256::new()
                .chain_update(k.map(|b| b ^ 0x5c))
                .chain_update(inner)
                .finalize()
        };
        let hex: String = full.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(sign(&key, 1, 2, 'y'), hex[..16]);
        assert_ne!(sign(&key, 1, 2, 'y'), sign(&key, 1, 2, 'n'));
        assert_ne!(sign(&key, 1, 2, 'y'), sign(&key, 3, 2, 'y'));
        assert_ne!(sign(&key, 1, 2, 'y'), sign(&[0x0c; 32], 1, 2, 'y'));
    }

    #[test]
    fn buttons_parse_strictly() {
        assert_eq!(parse_button("a:5:y:abc"), Some((5, 'y', "abc")));
        assert_eq!(parse_button("a:5:n:abc"), Some((5, 'n', "abc")));
        for bad in [
            "a:5:x:abc",
            "b:5:y:abc",
            "a:x:y:abc",
            "a:5:y",
            "a:5:y:abc:d",
        ] {
            assert_eq!(parse_button(bad), None, "{bad}");
        }
    }

    #[test]
    fn hidden_characters_become_spaces() {
        assert_eq!(clean("a\u{202E}b\u{200B}c\u{FEFF}\nd\te"), "a b c \nd e");
    }
}
