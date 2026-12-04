//! `falcon telegram`: long polling bot that routes allowed users' messages to agents.
//!
//! A routed message is stored in `telegram_inbox` in the same transaction that
//! advances the polling offset. The inbox row then carries the turn and its
//! delivery: the answer is saved before sending, so a failed send never reruns the
//! worker, and a rejected answer never holds the offset back.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::{
    collections::HashSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use teloxide::{
    ApiError, RequestError,
    prelude::*,
    types::{AllowedUpdate, CallbackQuery, ChatId, MessageId, ThreadId, Update, UpdateKind},
};
use tokio::{sync::Semaphore, task::JoinSet};

#[path = "telegram_notify.rs"]
mod notify;

type Result<T> = std::result::Result<T, Box<dyn Error>>;
/// Errors inside turn tasks: plain text, already free of the token.
type TaskResult<T> = std::result::Result<T, String>;

/// Telegram's limit for one message text, in UTF-16 code units.
const MESSAGE_LIMIT: usize = 4096;
const GENERIC_ERROR: &str = "Falcon: the agent could not answer. Details are in the local log.";
const EMPTY_ANSWER: &str = "Falcon: the agent returned an empty answer.";
const INTERRUPTED: &str =
    "Falcon: this turn was interrupted because Falcon stopped. Send the message again.";
/// Delivery attempts after which a transiently failing answer is dropped.
const MAX_DELIVERY_ATTEMPTS: i64 = 20;
/// Delivery attempts per message in one `--once` run; the rest wait for the next run.
const ONCE_DELIVERY_ATTEMPTS: i64 = 3;
/// getUpdates attempts in one `--once` run.
const ONCE_POLL_ATTEMPTS: u32 = 4;

#[derive(Deserialize)]
struct Config {
    agents_dir: PathBuf,
    telegram: Telegram,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Telegram {
    allowed_users: Vec<u64>,
    topics: Vec<Topic>,
    /// Turns of different topics that may run at the same time.
    #[serde(default = "default_parallel_turns")]
    max_parallel_turns: usize,
    /// Where approvals, alerts and reports go; default: the first topic.
    notify: Option<notify::Target>,
    #[serde(default = "notify::default_spend_factor")]
    spend_alert_factor: f64,
    #[serde(default = "notify::default_spend_min_tokens")]
    spend_alert_min_tokens: u64,
}

/// How often approvals, alerts and notifications are checked while polling.
const NOTIFY_EVERY: Duration = Duration::from_secs(2);

fn default_parallel_turns() -> usize {
    4
}

/// A route: a chat, and a forum topic in it unless `thread_id` is absent.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Topic {
    chat_id: i64,
    thread_id: Option<i32>,
    agent: String,
}

type Route = (i64, Option<i32>);

/// Parses `falcon telegram [--once] [--test-api-url <loopback URL>]`.
pub(crate) fn main(root: &Path, args: &[String]) -> Result<()> {
    let usage = "usage: falcon telegram [--once] [--test-api-url <loopback http URL>]";
    let mut once = false;
    let mut test_url = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--once" if !once => once = true,
            "--test-api-url" if test_url.is_none() => {
                test_url = Some(args.next().ok_or(usage)?.as_str());
            }
            _ => return Err(usage.into()),
        }
    }
    run(root, once, test_url)
}

fn load_validated(root: &Path) -> Result<(Telegram, notify::Target)> {
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let telegram = config.telegram;
    if telegram.allowed_users.is_empty() || telegram.topics.is_empty() {
        return Err("telegram allowlist and topics must not be empty".into());
    }
    if telegram.max_parallel_turns == 0 {
        return Err("telegram max_parallel_turns must be at least 1".into());
    }
    let mut routes = HashSet::new();
    let mut agents = HashSet::new();
    for topic in &telegram.topics {
        // Same checks as `falcon enqueue`, so a broken agent stops startup instead
        // of answering its first message with an error.
        crate::core::validate_agent(root, &topic.agent)
            .map_err(|e| format!("telegram topic agent {}: {e}", topic.agent))?;
        let instructions = root
            .join(&config.agents_dir)
            .join(&topic.agent)
            .join("AGENTS.md");
        if !instructions.is_file() {
            return Err(
                format!("telegram topic agent {}: AGENTS.md is missing", topic.agent).into(),
            );
        }
        if !routes.insert((topic.chat_id, topic.thread_id)) || !agents.insert(topic.agent.clone()) {
            return Err("telegram topics and agents must be unique".into());
        }
    }
    let notify = telegram.notify.unwrap_or(notify::Target {
        chat_id: telegram.topics[0].chat_id,
        thread_id: telegram.topics[0].thread_id,
    });
    if !telegram.topics.iter().any(|t| t.chat_id == notify.chat_id) {
        return Err("telegram notify chat_id must be the chat of a configured topic".into());
    }
    if !telegram.spend_alert_factor.is_finite() || telegram.spend_alert_factor < 1.0 {
        return Err("telegram spend_alert_factor must be a number of at least 1".into());
    }
    Ok((telegram, notify))
}

pub(crate) fn check_config(root: &Path) -> Result<()> {
    load_validated(root).map(|_| ())
}

pub(crate) fn recommended_thresholds() -> (usize, f64, u64) {
    (
        default_parallel_turns(),
        notify::default_spend_factor(),
        notify::default_spend_min_tokens(),
    )
}

fn run(root: &Path, once: bool, test_url: Option<&str>) -> Result<()> {
    let (telegram, notify) = load_validated(root)?;
    // The endpoint only changes with an explicit flag: an inherited environment
    // variable must not be able to send the token elsewhere.
    let api_url = match test_url {
        Some(value) => {
            let url = url::Url::parse(value).map_err(|_| "invalid test endpoint")?;
            if url.scheme() != "http"
                || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            {
                return Err("test endpoint must be loopback HTTP".into());
            }
            Some(url)
        }
        None => None,
    };
    let token = std::env::var("FALCON_TELEGRAM_TOKEN")
        .map_err(|_| "FALCON_TELEGRAM_TOKEN must be injected by keytwig")?;
    if token.is_empty() {
        return Err("telegram token is empty".into());
    }
    // SAFETY: this command runs before starting the Tokio runtime and its threads.
    unsafe { std::env::remove_var("FALCON_TELEGRAM_TOKEN") };
    let (mut db, db_path) = crate::core::database(root)?;
    let _lock = lock_instance(&db_path)?;
    prepare(&db)?;
    let secret = notify::prepare(&db)?;
    let interrupted = interrupt_turns(&mut db)?;
    if interrupted > 0 {
        eprintln!("falcon: telegram: {interrupted} turn(s) interrupted by an earlier stop");
    }
    drop(db);
    let mut bot = Bot::new(token.clone());
    if let Some(url) = api_url {
        bot = bot.set_api_url(url);
    }
    let shared = Arc::new(Shared {
        root: root.to_path_buf(),
        db_path,
        bot,
        token,
        allowed_users: telegram.allowed_users,
        topics: telegram.topics,
        turns: Semaphore::new(telegram.max_parallel_turns),
        busy: Mutex::new(HashSet::new()),
        once,
        notify: (notify.chat_id, notify.thread_id),
        alerts: notify::Alerts {
            spend_factor: telegram.spend_alert_factor,
            spend_min_tokens: telegram.spend_alert_min_tokens,
        },
        secret,
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve(shared))
}

/// One poller per bot and database: Telegram answers 409 to a second one anyway,
/// and two pollers would both run the stored turns.
#[cfg(unix)]
fn lock_instance(db_path: &Path) -> Result<fs::File> {
    use std::os::fd::AsRawFd;
    let mut path = db_path.as_os_str().to_owned();
    path.push(".telegram.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(path))?;
    // SAFETY: flock on a descriptor this function owns; released when it closes.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("another falcon telegram is already running on this database".into());
    }
    Ok(file)
}

#[cfg(not(unix))]
fn lock_instance(_db_path: &Path) -> Result<()> {
    Ok(())
}

fn prepare(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS telegram_offset (id INTEGER PRIMARY KEY CHECK(id=1), offset INTEGER NOT NULL);
         INSERT OR IGNORE INTO telegram_offset VALUES(1,0);
         CREATE TABLE IF NOT EXISTS telegram_inbox (
           update_id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL, thread_id INTEGER,
           private INTEGER NOT NULL, agent TEXT NOT NULL, prompt TEXT NOT NULL,
           task_id INTEGER, response TEXT, preview_id INTEGER,
           sent_parts INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0
         );",
    )
}

/// Marks turns that were running when Falcon stopped as failed and queues a
/// notice instead of their answer. Rerunning them is ticket 28.
fn interrupt_turns(db: &mut Connection) -> rusqlite::Result<usize> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE tasks SET status='failed' WHERE status='running' AND id IN
           (SELECT task_id FROM telegram_inbox WHERE response IS NULL AND task_id IS NOT NULL)",
        [],
    )?;
    let count = tx.execute(
        "UPDATE telegram_inbox SET response=?1 WHERE response IS NULL AND task_id IS NOT NULL",
        [INTERRUPTED],
    )?;
    tx.commit()?;
    Ok(count)
}

struct Shared {
    root: PathBuf,
    db_path: PathBuf,
    bot: Bot,
    token: String,
    allowed_users: Vec<u64>,
    topics: Vec<Topic>,
    turns: Semaphore,
    busy: Mutex<HashSet<Route>>,
    once: bool,
    /// Where approvals, alerts and reports go.
    notify: Route,
    alerts: notify::Alerts,
    /// Key of the approval buttons' HMAC.
    secret: [u8; 32],
}

impl Shared {
    fn db(&self) -> rusqlite::Result<Connection> {
        let db = Connection::open(&self.db_path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(db)
    }

    fn redact(&self, text: &str) -> String {
        text.replace(&self.token, "<token>")
    }

    fn topic(&self, route: Route) -> Option<&Topic> {
        self.topics
            .iter()
            .find(|t| (t.chat_id, t.thread_id) == route)
    }
}

/// Removes a topic from the busy set when its task ends, even by panic.
struct BusyGuard(Arc<Shared>, Route);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.0.busy.lock() {
            busy.remove(&self.1);
        }
    }
}

/// SIGTERM or Ctrl-C.
struct Stop {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
}

impl Stop {
    fn new() -> Result<Self> {
        Ok(Stop {
            #[cfg(unix)]
            term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
        })
    }

    async fn wait(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn serve(shared: Arc<Shared>) -> Result<()> {
    let mut stop = Stop::new()?;
    let mut offset: i32 =
        shared
            .db()?
            .query_row("SELECT offset FROM telegram_offset WHERE id=1", [], |r| {
                r.get(0)
            })?;
    let mut tasks = JoinSet::new();
    // With --once, rows already handed to a task in this run: a row left after a
    // failed delivery waits for the next run instead of spinning.
    let mut tried = HashSet::new();
    if shared.once {
        let updates = tokio::select! {
            updates = fetch(&shared, offset) => updates?,
            _ = stop.wait() => return shutdown(&shared),
        };
        let presses = store(&shared, updates, &mut offset)?;
        for press in presses {
            notify::press(&shared, press).await;
        }
        notify::tick(&shared).await;
        loop {
            dispatch(&shared, &mut tasks, &mut tried)?;
            if tasks.is_empty() {
                notify::tick(&shared).await;
                return Ok(());
            }
            tokio::select! {
                _ = tasks.join_next() => {}
                _ = stop.wait() => return shutdown(&shared),
            }
        }
    }
    let mut ticker = tokio::time::interval(NOTIFY_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The long poll survives the other branches: a tick does not restart it.
    let mut polling = std::pin::pin!(fetch(&shared, offset));
    loop {
        dispatch(&shared, &mut tasks, &mut tried)?;
        tokio::select! {
            updates = &mut polling => {
                let presses = store(&shared, updates?, &mut offset)?;
                polling.set(fetch(&shared, offset));
                for press in presses {
                    notify::press(&shared, press).await;
                }
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            _ = ticker.tick() => notify::tick(&shared).await,
            _ = stop.wait() => return shutdown(&shared),
        }
    }
}

/// Stops on a signal: running turns are marked failed, then the process exits.
/// Workers notice that Falcon is gone and their supervisors kill them.
fn shutdown(shared: &Shared) -> Result<()> {
    let interrupted = interrupt_turns(&mut shared.db()?)?;
    eprintln!("falcon: telegram stopped; {interrupted} running turn(s) marked failed");
    std::process::exit(143);
}

/// Long-polls getUpdates, retrying transient errors with a growing wait.
async fn fetch(shared: &Shared, offset: i32) -> Result<Vec<Update>> {
    let mut attempt = 0;
    loop {
        let result = shared
            .bot
            .get_updates()
            .offset(offset)
            .allowed_updates([AllowedUpdate::Message, AllowedUpdate::CallbackQuery])
            .timeout(if shared.once { 0 } else { 30 })
            .send()
            .await;
        let error = match result {
            Ok(updates) => return Ok(updates),
            Err(error) => error,
        };
        let reason = shared.redact(&describe(&error));
        if matches!(error, RequestError::Api(ApiError::InvalidToken)) {
            return Err(format!("Telegram getUpdates failed: {reason}").into());
        }
        attempt += 1;
        if shared.once && attempt >= ONCE_POLL_ATTEMPTS {
            return Err(format!("Telegram getUpdates failed {attempt} times: {reason}").into());
        }
        let wait = match &error {
            RequestError::RetryAfter(seconds) => seconds.duration(),
            _ => backoff(attempt.into()),
        };
        eprintln!("falcon: Telegram getUpdates failed ({reason}); retrying in {wait:?}");
        tokio::time::sleep(wait).await;
    }
}

/// 250 ms, doubling up to one minute.
fn backoff(attempt: i64) -> Duration {
    let exponent = u32::try_from(attempt.clamp(1, 9) - 1).unwrap_or(0);
    Duration::from_millis(250 * 2u64.pow(exponent)).min(Duration::from_secs(60))
}

/// Error text without URLs: a reqwest error would print the token in the URL.
fn describe(error: &RequestError) -> String {
    match error {
        RequestError::Api(api) => api.to_string(),
        RequestError::MigrateToChatId(_) => "chat migrated to a supergroup".into(),
        RequestError::RetryAfter(seconds) => format!("rate limited for {}s", seconds.seconds()),
        RequestError::Network(network) if network.is_timeout() => "network timeout".into(),
        RequestError::Network(_) => "network error".into(),
        RequestError::InvalidJson { .. } => "invalid response from Telegram".into(),
        RequestError::Io(_) => "I/O error".into(),
    }
}

/// Telegram refused the request itself; sending it again cannot succeed.
fn definitive(error: &RequestError) -> bool {
    match error {
        RequestError::Api(ApiError::Unknown(text)) => {
            ["Bad Request", "Forbidden", "Unauthorized", "Not Found"]
                .iter()
                .any(|prefix| text.starts_with(prefix))
        }
        RequestError::Api(_) | RequestError::MigrateToChatId(_) => true,
        _ => false,
    }
}

/// Saves routed messages from allowed users and advances the offset,
/// atomically; returns the button presses, handled after the commit.
fn store(shared: &Shared, updates: Vec<Update>, offset: &mut i32) -> Result<Vec<CallbackQuery>> {
    let mut presses = Vec::new();
    if updates.is_empty() {
        return Ok(presses);
    }
    let mut db = shared.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut next = *offset;
    for update in updates {
        next = next.max(
            i32::try_from(update.id.0.saturating_add(1))
                .map_err(|_| "Telegram update offset overflow")?,
        );
        let message = match update.kind {
            UpdateKind::Message(message) => message,
            UpdateKind::CallbackQuery(press) => {
                presses.push(press);
                continue;
            }
            _ => continue,
        };
        let (Some(user), Some(prompt)) = (message.from.as_ref(), message.text()) else {
            continue;
        };
        if !shared.allowed_users.contains(&user.id.0) {
            continue;
        }
        let route = (message.chat.id.0, message.thread_id.map(|t| t.0.0));
        let Some(topic) = shared.topic(route) else {
            continue;
        };
        tx.execute(
            "INSERT OR IGNORE INTO telegram_inbox(update_id,chat_id,thread_id,private,agent,prompt)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                update.id.0,
                route.0,
                route.1,
                message.chat.is_private(),
                topic.agent,
                prompt
            ],
        )?;
    }
    tx.execute("UPDATE telegram_offset SET offset=?1 WHERE id=1", [next])?;
    tx.commit()?;
    *offset = next;
    Ok(presses)
}

/// Starts the oldest waiting message of every idle topic.
fn dispatch(shared: &Arc<Shared>, tasks: &mut JoinSet<()>, tried: &mut HashSet<i64>) -> Result<()> {
    let db = shared.db()?;
    let mut statement =
        db.prepare("SELECT update_id, chat_id, thread_id FROM telegram_inbox ORDER BY update_id")?;
    let rows = statement
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<Vec<(i64, Route)>>>()?;
    let mut busy = shared.busy.lock().map_err(|_| "telegram state poisoned")?;
    for (update_id, route) in rows {
        if (shared.once && tried.contains(&update_id)) || !busy.insert(route) {
            continue;
        }
        tried.insert(update_id);
        let guard = BusyGuard(shared.clone(), route);
        let shared = shared.clone();
        tasks.spawn(async move {
            let _guard = guard;
            if let Err(error) = handle(&shared, update_id).await {
                eprintln!(
                    "falcon: telegram update {update_id}: {}",
                    shared.redact(&error)
                );
            }
        });
    }
    Ok(())
}

struct Row {
    update_id: i64,
    route: Route,
    private: bool,
    agent: String,
    prompt: String,
    response: Option<String>,
    preview_id: Option<i32>,
    sent_parts: i64,
    attempts: i64,
}

/// The live preview of one turn: the message being edited and its current text.
#[derive(Default)]
struct Preview {
    id: Option<i32>,
    shown: Option<String>,
}

fn text<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

async fn handle(shared: &Arc<Shared>, update_id: i64) -> TaskResult<()> {
    let row = shared
        .db()
        .and_then(|db| {
            db.query_row(
                "SELECT chat_id,thread_id,private,agent,prompt,response,preview_id,sent_parts,attempts
                 FROM telegram_inbox WHERE update_id=?1",
                [update_id],
                |r| {
                    Ok(Row {
                        update_id,
                        route: (r.get(0)?, r.get(1)?),
                        private: r.get(2)?,
                        agent: r.get(3)?,
                        prompt: r.get(4)?,
                        response: r.get(5)?,
                        preview_id: r.get(6)?,
                        sent_parts: r.get(7)?,
                        attempts: r.get(8)?,
                    })
                },
            )
            .optional()
        })
        .map_err(text)?;
    let Some(row) = row else {
        return Ok(());
    };
    if shared.topic(row.route).is_none() {
        delete(shared, update_id)?;
        return Err("route no longer configured; message dropped".into());
    }
    let mut preview = Preview {
        id: row.preview_id,
        shown: None,
    };
    let response = match &row.response {
        Some(response) => response.clone(),
        None => {
            let permit = shared.turns.acquire().await.map_err(text)?;
            let response = turn(shared, &row, &mut preview).await;
            drop(permit);
            shared
                .db()
                .and_then(|db| {
                    db.execute(
                        "UPDATE telegram_inbox SET response=?1, preview_id=?2 WHERE update_id=?3",
                        params![response, preview.id, update_id],
                    )
                })
                .map_err(text)?;
            response
        }
    };
    deliver(shared, &row, &response, preview).await
}

/// Runs the agent with a live preview. Errors go to the local log; the chat gets a
/// short notice, never internal details or CLI output.
async fn turn(shared: &Arc<Shared>, row: &Row, preview: &mut Preview) -> String {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(64);
    let root = shared.root.clone();
    let db_path = shared.db_path.clone();
    let (agent, prompt, update_id) = (row.agent.clone(), row.prompt.clone(), row.update_id);
    let mut work = tokio::task::spawn_blocking(move || {
        crate::telegram_progress::install(tx);
        let result = crate::core::run_observed(&root, &agent, &prompt, &mut |task_id| {
            let saved = Connection::open(&db_path).and_then(|db| {
                db.busy_timeout(Duration::from_secs(5))?;
                // telegram_tasks outlives the inbox row: alerts skip turns
                // whose failure was already answered in their own chat.
                db.execute(
                    "INSERT OR IGNORE INTO telegram_tasks(task_id) VALUES (?1)",
                    [task_id],
                )?;
                db.execute(
                    "UPDATE telegram_inbox SET task_id=?1 WHERE update_id=?2",
                    params![task_id, update_id],
                )
            });
            if let Err(error) = saved {
                eprintln!("falcon: telegram update {update_id}: task id not saved: {error}");
            }
        });
        crate::telegram_progress::clear();
        result.map_err(|e| e.to_string())
    });
    let mut streamed = String::new();
    let mut last_preview: Option<Instant> = None;
    let result = loop {
        tokio::select! {
            result = &mut work => break result,
            Some(delta) = rx.recv() => {
                if streamed.len() < MESSAGE_LIMIT * 4 {
                    streamed.push_str(&delta);
                }
                if !streamed.trim().is_empty()
                    && last_preview.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                {
                    last_preview = Some(Instant::now());
                    show_preview(shared, row, &truncate(&streamed, MESSAGE_LIMIT), preview).await;
                }
            }
        }
    };
    let agent = &row.agent;
    match result {
        Ok(Ok(answer)) if answer.trim().is_empty() => {
            eprintln!("falcon: telegram update {update_id}: agent {agent} gave an empty answer");
            EMPTY_ANSWER.into()
        }
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            eprintln!(
                "falcon: telegram update {update_id}: agent {agent} failed: {}",
                shared.redact(&error)
            );
            GENERIC_ERROR.into()
        }
        Err(_) => {
            eprintln!("falcon: telegram update {update_id}: agent {agent} worker thread failed");
            GENERIC_ERROR.into()
        }
    }
}

async fn show_preview(shared: &Shared, row: &Row, text: &str, preview: &mut Preview) {
    let limit = Duration::from_secs(5);
    let (chat, thread) = row.route;
    if row.private {
        // sendMessageDraft is not in teloxide yet. Build the URL as a string: a real
        // token contains ':', which `Url::join` would read as a URL scheme.
        let base = shared.bot.api_url();
        let url = format!(
            "{}/bot{}/sendMessageDraft",
            base.as_str().trim_end_matches('/'),
            shared.token
        );
        let mut body =
            serde_json::json!({"chat_id": chat, "draft_id": row.update_id + 1, "text": text});
        if let Some(thread) = thread {
            body["message_thread_id"] = thread.into();
        }
        let sent =
            tokio::time::timeout(limit, shared.bot.client().post(url).json(&body).send()).await;
        if !matches!(sent, Ok(Ok(ref response)) if response.status().is_success()) {
            eprintln!("falcon: Telegram live draft unavailable");
        }
    } else if let Some(id) = preview.id {
        if preview.shown.as_deref() != Some(text) {
            let sent = tokio::time::timeout(
                limit,
                shared
                    .bot
                    .edit_message_text(ChatId(chat), MessageId(id), text)
                    .send(),
            )
            .await;
            if matches!(sent, Ok(Ok(_))) {
                preview.shown = Some(text.to_owned());
            } else {
                eprintln!("falcon: Telegram preview update unavailable");
            }
        }
    } else {
        let mut request = shared.bot.send_message(ChatId(chat), text);
        if let Some(thread) = thread {
            request = request.message_thread_id(ThreadId(MessageId(thread)));
        }
        match tokio::time::timeout(limit, request.send()).await {
            Ok(Ok(message)) => {
                preview.id = Some(message.id.0);
                preview.shown = Some(text.to_owned());
            }
            _ => eprintln!("falcon: Telegram preview unavailable"),
        }
    }
}

/// Sends the answer in parts of at most 4,096 characters, the first one as an edit
/// of the preview when there is one. A definitive refusal drops the answer and is
/// reported; transient failures are retried with a growing wait.
async fn deliver(
    shared: &Shared,
    row: &Row,
    response: &str,
    mut preview: Preview,
) -> TaskResult<()> {
    let parts = split(response, MESSAGE_LIMIT);
    let (chat, thread) = row.route;
    let mut part = usize::try_from(row.sent_parts).unwrap_or(0);
    let mut attempts = row.attempts;
    let mut budget = if shared.once {
        ONCE_DELIVERY_ATTEMPTS
    } else {
        MAX_DELIVERY_ATTEMPTS
    };
    while part < parts.len() {
        if attempts > 0 {
            tokio::time::sleep(backoff(attempts)).await;
        }
        let editing = part == 0 && preview.id.is_some();
        let result = if editing {
            if preview.shown.as_deref() == Some(parts[0].as_str()) {
                Ok(())
            } else {
                match shared
                    .bot
                    .edit_message_text(
                        ChatId(chat),
                        MessageId(preview.id.unwrap_or_default()),
                        &parts[0],
                    )
                    .send()
                    .await
                {
                    Ok(_) | Err(RequestError::Api(ApiError::MessageNotModified)) => Ok(()),
                    Err(error) => Err(error),
                }
            }
        } else {
            let mut request = shared.bot.send_message(ChatId(chat), &parts[part]);
            if let Some(thread) = thread {
                request = request.message_thread_id(ThreadId(MessageId(thread)));
            }
            request.send().await.map(|_| ())
        };
        match result {
            Ok(()) => {
                part += 1;
                attempts = 0;
                shared
                    .db()
                    .and_then(|db| {
                        db.execute(
                            "UPDATE telegram_inbox SET sent_parts=?1, attempts=0 WHERE update_id=?2",
                            params![part as i64, row.update_id],
                        )
                    })
                    .map_err(text)?;
            }
            Err(error) if editing && definitive(&error) => {
                // The preview message is gone or locked: send the answer as new messages.
                eprintln!(
                    "falcon: telegram update {}: preview edit refused ({}); sending a new message",
                    row.update_id,
                    describe(&error)
                );
                preview.id = None;
            }
            Err(error) if definitive(&error) => {
                delete(shared, row.update_id)?;
                return Err(format!(
                    "Telegram rejected the answer of agent {}: {}",
                    row.agent,
                    describe(&error)
                ));
            }
            Err(error) => {
                attempts += 1;
                budget -= 1;
                if attempts >= MAX_DELIVERY_ATTEMPTS {
                    delete(shared, row.update_id)?;
                    return Err(format!(
                        "delivery failed {attempts} times, answer dropped: {}",
                        describe(&error)
                    ));
                }
                shared
                    .db()
                    .and_then(|db| {
                        db.execute(
                            "UPDATE telegram_inbox SET attempts=?1 WHERE update_id=?2",
                            params![attempts, row.update_id],
                        )
                    })
                    .map_err(text)?;
                if budget == 0 {
                    return Err(format!(
                        "delivery postponed to the next run: {}",
                        describe(&error)
                    ));
                }
            }
        }
    }
    delete(shared, row.update_id)
}

fn delete(shared: &Shared, update_id: i64) -> TaskResult<()> {
    shared
        .db()
        .and_then(|db| db.execute("DELETE FROM telegram_inbox WHERE update_id=?1", [update_id]))
        .map(|_| ())
        .map_err(text)
}

fn utf16_len(c: char) -> usize {
    c.len_utf16()
}

/// The longest prefix of `text` within `limit` UTF-16 units.
fn truncate(text: &str, limit: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += utf16_len(*c);
            units <= limit
        })
        .collect()
}

/// Splits `text` into non-blank parts of at most `limit` UTF-16 units, preferring
/// to break after a newline, then after a space. Whitespace at the cut is dropped,
/// as Telegram trims it anyway; all other characters are kept in order.
fn split(text: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let head = truncate(rest, limit);
        if head.len() == rest.len() {
            parts.push(head);
            break;
        }
        let cut = head
            .rfind('\n')
            .or_else(|| head.rfind(' '))
            .filter(|&i| i > 0)
            .map_or(head.len(), |i| i + 1);
        parts.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start();
    }
    parts.retain(|part| !part.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_keeps_parts_within_limit_and_all_text() {
        let text = format!("{}\n{}", "a".repeat(3000), "b".repeat(1999));
        let parts = split(&text, 4096);
        assert_eq!(parts, vec!["a".repeat(3000), "b".repeat(1999)]);
        let long = "x".repeat(9000);
        let parts = split(&long, 4096);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 4096));
        assert_eq!(parts.concat(), long);
    }

    #[test]
    fn split_counts_utf16_units() {
        let emoji = "😀".repeat(3000);
        let parts = split(&emoji, 4096);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 4096));
        assert_eq!(parts.concat(), emoji);
    }

    #[test]
    fn split_drops_blank_text() {
        assert!(split("", 4096).is_empty());
        assert!(split(" \n\t", 4096).is_empty());
        assert_eq!(split("hi", 4096), vec!["hi"]);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(1), Duration::from_millis(250));
        assert_eq!(backoff(2), Duration::from_millis(500));
        assert_eq!(backoff(50), Duration::from_secs(60));
    }
}
