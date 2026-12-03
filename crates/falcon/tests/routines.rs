#![cfg(all(feature = "core", feature = "worker-fake"))]
use rusqlite::Connection;
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn fixture(config: &str) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database='falcon.db'\nagents_dir='agents'\n{config}"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    fs::write(
        agent.join("response.toml"),
        "response='ok'\ninput=1\ncache_read=0\ncache_write=0\noutput=1\n",
    )
    .unwrap();
    root
}
fn start(root: &Path) -> Daemon {
    Daemon(
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root)
            .arg("daemon")
            .env("TEST_HOOK_SECRET", TOKEN)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
/// A 40-character test token, above the 32-character minimum.
const TOKEN: &str = "test-token-0123456789-0123456789-abcdefg";
/// Starts a daemon with stderr captured in `name` inside the root.
fn start_logged(root: &Path, name: &str, token: &str) -> Daemon {
    Daemon(
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root)
            .arg("daemon")
            .env("TEST_HOOK_SECRET", token)
            .stdout(Stdio::null())
            .stderr(fs::File::create(root.join(name)).unwrap())
            .spawn()
            .unwrap(),
    )
}
/// Waits for a daemon expected to stop at startup and returns its stderr.
fn startup_failure(root: &Path, token: &str) -> String {
    let mut daemon = start_logged(root, "startup.log", token);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "daemon did not stop at startup");
        thread::sleep(Duration::from_millis(30));
    };
    assert!(!status.success(), "daemon accepted the configuration");
    fs::read_to_string(root.join("startup.log")).unwrap()
}
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn connect(port: u16) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
            Err(e) => panic!("webhook not listening: {e}"),
        }
    }
}
fn post(stream: &mut TcpStream, token: &str) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    // One write, errors ignored: `write!(..).unwrap()` sent the request in
    // pieces, and a server that answers 503 and closes at once resets the
    // connection under the later pieces (ECONNRESET on write, seen under load).
    let request = format!(
        "POST /hooks/hook HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
    );
    let _ = stream.write_all(request.as_bytes());
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}
fn hook_config(port: u16) -> String {
    format!(
        "webhook_listen='127.0.0.1:{port}'\n[[routines]]\nname='hook'\nagent='tester'\nprompt='event'\nwebhook_token_env='TEST_HOOK_SECRET'\n"
    )
}
fn wait_tasks(root: &Path, count: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(db) = Connection::open(root.join("falcon.db")) {
            let n = db
                .query_row(
                    "select count(*) from tasks where status='completed'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0);
            if n >= count {
                return;
            }
        }
        assert!(Instant::now() < deadline, "routine did not complete");
        thread::sleep(Duration::from_millis(40));
    }
}
#[test]
fn scheduled_routine_runs_automatically() {
    let root =
        fixture("[[routines]]\nname='pulse'\nagent='tester'\nprompt='clock'\nevery_seconds=1\n");
    let _daemon = start(root.path());
    wait_tasks(root.path(), 1);
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let prompt: String = db
        .query_row("select prompt from tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(prompt, "clock");
}
#[test]
fn webhook_requires_token_and_enqueues_routine() {
    let port = free_port();
    let root = fixture(&hook_config(port));
    let _daemon = start(root.path());
    let send = |token: &str| post(&mut connect(port), token);
    assert!(send("wrong").starts_with("HTTP/1.1 401"));
    assert!(send(TOKEN).starts_with("HTTP/1.1 202"));
    wait_tasks(root.path(), 1);
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let (n, p): (i64, String) = db
        .query_row("select count(*),min(prompt) from tasks", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((n, p.as_str()), (1, "event"));
}

#[test]
fn daily_schedule_runs_once_with_two_daemons() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let minute = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 86400
        / 60;
    let root = fixture(&format!(
        "[[routines]]\nname='daily'\nagent='tester'\nprompt='daily test'\ndaily_utc='{:02}:{:02}'\n",
        minute / 60,
        minute % 60
    ));
    // A previous run makes this a restart, so today's passed time still runs once.
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.execute_batch("CREATE TABLE routine_runs (name TEXT NOT NULL, scheduled_at INTEGER NOT NULL, PRIMARY KEY(name, scheduled_at)); INSERT INTO routine_runs VALUES ('daily', 0);").unwrap();
    drop(db);
    let _first = start(root.path());
    let _second = start(root.path());
    wait_tasks(root.path(), 1);
    thread::sleep(Duration::from_millis(800));
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let count: i64 = db
        .query_row("select count(*) from tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

fn current_minute() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let minute = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 86400
        / 60;
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

#[test]
fn daily_routine_already_past_does_not_run_on_first_start() {
    let root = fixture(&format!(
        "[[routines]]\nname='daily'\nagent='tester'\nprompt='daily test'\ndaily_utc='{}'\n[[routines]]\nname='pulse'\nagent='tester'\nprompt='clock'\nevery_seconds=1\n",
        current_minute()
    ));
    let _daemon = start(root.path());
    // The interval routine proves the scheduler ticked.
    wait_tasks(root.path(), 2);
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let daily: i64 = db
        .query_row(
            "select count(*) from tasks where prompt='daily test'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(daily, 0, "daily routine ran on first start");
}

#[test]
fn webhook_answers_while_idle_connections_are_open() {
    let port = free_port();
    let root = fixture(&hook_config(port));
    let _daemon = start(root.path());
    let idle: Vec<TcpStream> = (0..30).map(|_| connect(port)).collect();
    thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let response = post(&mut connect(port), TOKEN);
    let elapsed = started.elapsed();
    assert!(response.starts_with("HTTP/1.1 202"), "{response:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "answered after {elapsed:?}"
    );
    drop(idle);
}

#[test]
fn second_daemon_with_webhook_continues_without_listening() {
    let port = free_port();
    let root = fixture(&format!(
        "{}[[routines]]\nname='pulse'\nagent='tester'\nprompt='clock'\nevery_seconds=1\n",
        hook_config(port)
    ));
    let _first = start(root.path());
    connect(port);
    let mut second = start_logged(root.path(), "second.log", TOKEN);
    let deadline = Instant::now() + Duration::from_secs(5);
    let log = loop {
        let log = fs::read_to_string(root.path().join("second.log")).unwrap_or_default();
        if log.contains("not listening") {
            break log;
        }
        assert!(
            second.0.try_wait().unwrap().is_none(),
            "second daemon stopped: {log}"
        );
        assert!(Instant::now() < deadline, "no notice on stderr: {log}");
        thread::sleep(Duration::from_millis(30));
    };
    assert!(log.contains(&format!("127.0.0.1:{port}")), "{log}");
    thread::sleep(Duration::from_millis(500));
    assert!(second.0.try_wait().unwrap().is_none(), "second daemon died");
    let status = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("status")
        .output()
        .unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    let pid = second.0.id();
    assert!(
        status.contains(&format!("daemon {pid}: webhook not listening")),
        "{status}"
    );
    assert_eq!(
        post(&mut connect(port), TOKEN).get(..12),
        Some("HTTP/1.1 202")
    );
    drop(second);
    // The notice expires a few seconds after its daemon stops refreshing it.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .arg("status")
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&status.stdout).into_owned();
        if !status.contains("not listening") {
            break;
        }
        assert!(Instant::now() < deadline, "stale notice: {status}");
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn short_webhook_token_is_rejected_at_startup() {
    let root = fixture(&hook_config(free_port()));
    let stderr = startup_failure(root.path(), &"x".repeat(31));
    assert!(stderr.contains("at least 32"), "{stderr}");
}

#[test]
fn routine_on_missing_or_invalid_agent_is_rejected_at_startup() {
    let root =
        fixture("[[routines]]\nname='ghost'\nagent='nobody'\nprompt='clock'\nevery_seconds=1\n");
    let stderr = startup_failure(root.path(), TOKEN);
    assert!(stderr.contains("routine ghost"), "{stderr}");
    let root =
        fixture("[[routines]]\nname='broken'\nagent='tester'\nprompt='clock'\nevery_seconds=1\n");
    fs::remove_file(root.path().join("agents/tester/AGENTS.md")).unwrap();
    let stderr = startup_failure(root.path(), TOKEN);
    assert!(stderr.contains("routine broken"), "{stderr}");
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let tasks: i64 = db
        .query_row("select count(*) from tasks", [], |r| r.get(0))
        .unwrap_or(0);
    assert_eq!(tasks, 0);
}

/// M32-1: beyond the connection cap a valid request is refused with 503, and the
/// idle connections that reach their deadline leave no line on stderr.
#[test]
fn webhook_over_the_connection_cap_answers_503_without_stderr_noise() {
    let port = free_port();
    let root = fixture(&hook_config(port));
    let _daemon = start_logged(root.path(), "daemon.log", TOKEN);
    let idle: Vec<TcpStream> = (0..70).map(|_| connect(port)).collect();
    thread::sleep(Duration::from_millis(200));
    // Over the cap the server answers 503 and closes without reading the
    // request; the client can then see a reset instead of the answer (an empty
    // response here), which is a refusal too. Some attempt shows the 503.
    let refused: Vec<String> = (0..5).map(|_| post(&mut connect(port), TOKEN)).collect();
    assert!(
        refused
            .iter()
            .all(|r| r.is_empty() || r.starts_with("HTTP/1.1 503"))
            && refused.iter().any(|r| r.starts_with("HTTP/1.1 503")),
        "{refused:?}"
    );
    // Every idle connection has a two-second deadline.
    thread::sleep(Duration::from_millis(2600));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = post(&mut connect(port), TOKEN);
        if response.starts_with("HTTP/1.1 202") {
            break;
        }
        assert!(
            response.is_empty() || response.starts_with("HTTP/1.1 503"),
            "{response:?}"
        );
        assert!(Instant::now() < deadline, "webhook stayed saturated");
        thread::sleep(Duration::from_millis(200));
    }
    // Let the last idle connections finish before reading the log.
    thread::sleep(Duration::from_millis(2600));
    let log = fs::read_to_string(root.path().join("daemon.log")).unwrap();
    assert!(!log.contains("webhook request"), "{log}");
    drop(idle);
    wait_tasks(root.path(), 1);
}
