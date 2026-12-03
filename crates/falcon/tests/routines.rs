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
            .env("TEST_HOOK_SECRET", "secret-value")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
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
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let root = fixture(&format!(
        "webhook_listen='127.0.0.1:{port}'\n[[routines]]\nname='hook'\nagent='tester'\nprompt='event'\nwebhook_token_env='TEST_HOOK_SECRET'\n"
    ));
    let _daemon = start(root.path());
    let send = |token: &str| {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
                Err(e) => panic!("webhook not listening: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(stream,"POST /hooks/hook HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    };
    assert!(send("wrong").starts_with("HTTP/1.1 401"));
    assert!(send("secret-value").starts_with("HTTP/1.1 202"));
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
