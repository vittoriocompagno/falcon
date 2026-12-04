//! Routines enqueue normal tasks, so retries and worker isolation remain in the daemon.
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    error::Error,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const MAX_HEADERS: usize = 8192;
/// Shortest accepted webhook token, in characters.
const MIN_TOKEN_CHARS: usize = 32;
/// Webhook connections served at once; each has its own thread and a 2 s deadline.
const MAX_CONNECTIONS: usize = 64;
/// How long a daemon notice stays in `falcon status` without a refresh.
const NOTICE_SECONDS: i64 = 3;

#[derive(Deserialize)]
struct Config {
    webhook_listen: Option<SocketAddr>,
    #[serde(default)]
    routines: Vec<Routine>,
}
#[derive(Clone, Deserialize)]
struct Routine {
    name: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    prompt: String,
    every_seconds: Option<u64>,
    daily_utc: Option<String>,
    webhook_token_env: Option<String>,
    /// `"tokens"`: instead of a task, queue a token summary of the last 24
    /// hours for `falcon telegram` to send. No agent, no model turn.
    report: Option<String>,
}

/// Messages for the user that `falcon telegram` sends to its notify chat:
/// reports from routines and alerts. `key` makes each one unique.
pub(crate) const NOTIFICATIONS: &str = "CREATE TABLE IF NOT EXISTS notifications (
       id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, text TEXT NOT NULL,
       created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
       sent_at TEXT, failed TEXT, attempts INTEGER NOT NULL DEFAULT 0
     );";
struct Hook {
    routine: Routine,
    token: Vec<u8>,
}

/// Validates everything and binds the webhook socket before starting background threads.
pub(crate) fn start(root: &Path, database: &Path) -> Result<()> {
    let config: Config = toml::from_str(&std::fs::read_to_string(root.join("falcon.toml"))?)?;
    if config.routines.is_empty() {
        return Ok(());
    }
    let mut names = HashSet::new();
    let mut scheduled = Vec::new();
    let mut hooks = Vec::new();
    for routine in config.routines {
        if routine.name.is_empty()
            || !routine
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            || !names.insert(routine.name.clone())
        {
            return Err(
                "routine names must be unique and contain only letters, digits, _ or -".into(),
            );
        }
        if let Some(report) = &routine.report {
            if report != "tokens" {
                return Err(format!(
                    "routine {}: report must be \"tokens\", not {report:?}",
                    routine.name
                )
                .into());
            }
            if !routine.agent.is_empty() || !routine.prompt.is_empty() {
                return Err(format!(
                    "routine {}: a report routine has no agent or prompt",
                    routine.name
                )
                .into());
            }
            if routine.webhook_token_env.is_some() {
                return Err(format!(
                    "routine {}: a report routine runs on a schedule, not from a webhook",
                    routine.name
                )
                .into());
            }
        } else {
            crate::core::validate_agent(root, &routine.agent).map_err(|error| {
                format!(
                    "routine {}: agent {} invalid: {error}",
                    routine.name, routine.agent
                )
            })?;
            if routine.prompt.is_empty() {
                return Err("routine prompt must not be empty".into());
            }
        }
        if routine.every_seconds == Some(0)
            || routine.every_seconds.is_some_and(|x| x > i64::MAX as u64)
            || (routine.every_seconds.is_some() && routine.daily_utc.is_some())
        {
            return Err("routine must specify a positive every_seconds or a daily_utc time".into());
        }
        if let Some(time) = &routine.daily_utc {
            parse_daily(time)?;
        }
        if routine.every_seconds.is_some() || routine.daily_utc.is_some() {
            scheduled.push(routine.clone());
        }
        if let Some(var) = &routine.webhook_token_env {
            if var.is_empty() || !var.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                return Err("invalid webhook token environment variable name".into());
            }
            let token = std::env::var(var)
                .map_err(|_| format!("webhook token environment variable {var} is missing"))?;
            if token.is_empty() || token.contains(['\r', '\n']) {
                return Err(format!("webhook token environment variable {var} is invalid").into());
            }
            if token.chars().count() < MIN_TOKEN_CHARS {
                return Err(format!(
                    "webhook token in {var} must be at least {MIN_TOKEN_CHARS} characters"
                )
                .into());
            }
            hooks.push(Hook {
                routine: routine.clone(),
                token: token.into_bytes(),
            });
        }
        if routine.every_seconds.is_none()
            && routine.daily_utc.is_none()
            && routine.webhook_token_env.is_none()
        {
            return Err(format!("routine {} has no trigger", routine.name).into());
        }
    }
    let listener = if hooks.is_empty() {
        None
    } else {
        let address = config
            .webhook_listen
            .ok_or("webhook_listen is required for webhook routines")?;
        if !matches!(address.ip(), IpAddr::V4(ip) if ip.is_loopback())
            && !matches!(address.ip(), IpAddr::V6(ip) if ip.is_loopback())
        {
            return Err("webhook_listen must use a loopback address".into());
        }
        match TcpListener::bind(address) {
            Ok(listener) => Some(listener),
            // Another daemon on this root usually holds the port; this one still works the queue.
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                let notice = format!("webhook not listening: {address} already in use");
                eprintln!("falcon: {notice}; continuing without webhooks");
                publish_notice(database, notice)?;
                None
            }
            Err(error) => return Err(error.into()),
        }
    };
    // SAFETY: daemon startup is still single-threaded; no worker can observe these variables.
    for hook in &hooks {
        if let Some(name) = &hook.routine.webhook_token_env {
            unsafe {
                std::env::remove_var(name);
            }
        }
    }
    if !scheduled.is_empty() {
        let conn = Connection::open(database)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS routine_runs (name TEXT NOT NULL, scheduled_at INTEGER NOT NULL, PRIMARY KEY(name, scheduled_at));")?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        for routine in scheduled.iter().filter(|r| r.daily_utc.is_some()) {
            // First start of a daily routine: today's passed time counts as done, not as missed.
            if let Some(slot) = slot(routine, now) {
                conn.execute(
                    "INSERT INTO routine_runs(name,scheduled_at) SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM routine_runs WHERE name=?1)",
                    params![routine.name, slot],
                )?;
            }
        }
        let database = database.to_path_buf();
        thread::spawn(move || {
            let mut last_seen = HashMap::new();
            loop {
                match SystemTime::now().duration_since(UNIX_EPOCH) {
                    Ok(now) => {
                        for routine in &scheduled {
                            if let Some(slot) = slot(routine, now.as_secs())
                                && last_seen.get(&routine.name) != Some(&slot)
                            {
                                match enqueue_scheduled(&database, routine, slot) {
                                    Ok(()) => {
                                        last_seen.insert(routine.name.clone(), slot);
                                    }
                                    Err(error) => eprintln!("routine {}: {error}", routine.name),
                                }
                            }
                        }
                    }
                    Err(error) => eprintln!("routine clock: {error}"),
                }
                thread::sleep(Duration::from_millis(200));
            }
        });
    }
    if let Some(listener) = listener {
        let hooks = Arc::new(hooks);
        let database = database.to_path_buf();
        let active = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(mut stream) => {
                        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                            active.fetch_sub(1, Ordering::SeqCst);
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            continue;
                        }
                        let (hooks, database, active) =
                            (hooks.clone(), database.clone(), active.clone());
                        thread::spawn(move || {
                            if let Err(error) = serve(stream, &hooks, &database) {
                                eprintln!("webhook request: {error}");
                            }
                            active.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    Err(error) => eprintln!("webhook listener: {error}"),
                }
            }
        });
    }
    Ok(())
}
/// Shows `notice` as `daemon <pid>: <notice>` in `falcon status` while this daemon runs.
fn publish_notice(database: &Path, notice: String) -> Result<()> {
    let refresh = move |conn: &Connection| {
        conn.execute(
            "INSERT OR REPLACE INTO daemon_notices(pid,notice,until) VALUES (?1,?2,unixepoch()+?3)",
            params![std::process::id(), notice, NOTICE_SECONDS],
        )
    };
    let conn = connect(database)?;
    refresh(&conn)?;
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(1));
            if let Err(error) = refresh(&conn) {
                eprintln!("daemon notice: {error}");
            }
        }
    });
    Ok(())
}
fn parse_daily(value: &str) -> Result<u64> {
    let (hour, minute) = value.split_once(':').ok_or("daily_utc must be HH:MM")?;
    if hour.len() != 2 || minute.len() != 2 {
        return Err("daily_utc must be HH:MM".into());
    }
    let h: u64 = hour.parse()?;
    let m: u64 = minute.parse()?;
    if h > 23 || m > 59 {
        return Err("daily_utc must be HH:MM".into());
    }
    Ok(h * 3600 + m * 60)
}
fn slot(routine: &Routine, now: u64) -> Option<i64> {
    let timestamp = if let Some(period) = routine.every_seconds {
        now - now % period
    } else {
        let today = now - now % 86400;
        let target = today + parse_daily(routine.daily_utc.as_deref()?).ok()?;
        if target > now {
            return None;
        }
        target
    };
    i64::try_from(timestamp).ok()
}
fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}
fn enqueue_scheduled(path: &Path, routine: &Routine, at: i64) -> rusqlite::Result<()> {
    let mut conn = connect(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO routine_runs(name,scheduled_at) VALUES (?1,?2)",
        params![routine.name, at],
    )?;
    if inserted == 1 && routine.report.is_some() {
        tx.execute_batch(NOTIFICATIONS)?;
        tx.execute(
            "INSERT OR IGNORE INTO notifications(key,text) VALUES (?1,?2)",
            params![
                format!("report:{}:{at}", routine.name),
                token_report(&tx, at)?
            ],
        )?;
    } else if inserted == 1 {
        tx.execute(
            "INSERT INTO tasks(agent,prompt,status) VALUES (?1,?2,'queued')",
            params![routine.agent, routine.prompt],
        )?;
    }
    tx.commit()
}

/// Tokens per agent in the 24 hours before `at` (Unix seconds), from the ledger.
fn token_report(db: &Connection, at: i64) -> rusqlite::Result<String> {
    let mut statement = db.prepare(
        "SELECT agent, count(DISTINCT turn_id), sum(input), sum(cache_read), sum(cache_write), sum(output)
         FROM ledger
         WHERE ts >= strftime('%Y-%m-%dT%H:%M:%fZ', ?1 - 86400, 'unixepoch')
           AND ts < strftime('%Y-%m-%dT%H:%M:%fZ', ?1, 'unixepoch')
         GROUP BY agent ORDER BY agent",
    )?;
    let rows = statement
        .query_map([at], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                [r.get::<_, i64>(2)?, r.get(3)?, r.get(4)?, r.get(5)?],
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let end: String = db.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M', ?1, 'unixepoch')",
        [at],
        |r| r.get(0),
    )?;
    let mut text = format!("Falcon tokens, 24 hours to {end} UTC\n");
    if rows.is_empty() {
        text.push_str("No turns.");
        return Ok(text);
    }
    let mut total = [0i64; 4];
    for (agent, turns, [input, cache_read, cache_write, output]) in &rows {
        for (sum, value) in total
            .iter_mut()
            .zip([input, cache_read, cache_write, output])
        {
            *sum += value;
        }
        text.push_str(&format!(
            "{agent}: {turns} turns, input {input}, output {output}, cache read {cache_read}, cache write {cache_write}\n"
        ));
    }
    text.push_str(&format!(
        "Total: input {}, output {}, cache read {}, cache write {}",
        total[0], total[3], total[1], total[2]
    ));
    Ok(text)
}
fn same_token(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}
fn serve(mut stream: TcpStream, hooks: &[Hook], database: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let deadline = Instant::now() + Duration::from_secs(2);
    // Each read waits at most until the deadline, so a connection lasts about 2 s at most.
    while buf.len() < MAX_HEADERS && !buf.ends_with(b"\r\n\r\n") {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => buf.push(byte[0]),
            // A client that sends nothing in time is a normal, uninteresting 400.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    let body_length = std::str::from_utf8(&buf).ok().and_then(|headers| {
        let fields: Vec<_> = headers
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .collect();
        if fields
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("transfer-encoding"))
        {
            return None;
        }
        let lengths: Vec<_> = fields
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
            .collect();
        match lengths.as_slice() {
            [] => Some(0),
            [(_, value)] => value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|length| *length <= 65536),
            _ => None,
        }
    });
    let mut body_valid = false;
    if let Some(mut remaining) = body_length {
        let mut chunk = [0u8; 4096];
        while let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| remaining > 0 && !d.is_zero())
        {
            stream.set_read_timeout(Some(left))?;
            let size = remaining.min(chunk.len());
            match stream.read(&mut chunk[..size]) {
                Ok(0) | Err(_) => break,
                Ok(count) => remaining -= count,
            }
        }
        body_valid = remaining == 0;
    }
    let status = if !buf.ends_with(b"\r\n\r\n") || !body_valid {
        "400 Bad Request"
    } else if let Ok(headers) = std::str::from_utf8(&buf) {
        let mut lines = headers.split("\r\n");
        let request = lines.next().unwrap_or_default();
        let mut parts = request.split_whitespace();
        let method = parts.next();
        let path = parts.next();
        let version = parts.next();
        if method != Some("POST") || version != Some("HTTP/1.1") || parts.next().is_some() {
            "400 Bad Request"
        } else {
            let path = path.unwrap_or_default();
            if let Some(hook) = hooks
                .iter()
                .find(|h| path.strip_prefix("/hooks/") == Some(h.routine.name.as_str()))
            {
                let mut authorization = lines
                    .filter_map(|line| line.split_once(':'))
                    .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim());
                let token = authorization.next().and_then(|v| v.strip_prefix("Bearer "));
                if authorization.next().is_some()
                    || !token.is_some_and(|t| same_token(t.as_bytes(), &hook.token))
                {
                    "401 Unauthorized"
                } else {
                    match connect(database).and_then(|conn| {
                        conn.execute(
                            "INSERT INTO tasks(agent,prompt,status) VALUES (?1,?2,'queued')",
                            params![hook.routine.agent, hook.routine.prompt],
                        )
                    }) {
                        Ok(_) => "202 Accepted",
                        Err(_) => "500 Internal Server Error",
                    }
                }
            } else {
                "404 Not Found"
            }
        }
    } else {
        "400 Bad Request"
    };
    let answered = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .and_then(|_| stream.flush());
    // A client that hung up before reading the answer is not an error worth a line.
    match answered {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}
