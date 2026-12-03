#![cfg(all(feature = "core", feature = "worker-fake"))]
use rusqlite::Connection;
use std::{
    fs,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

#[test]
fn daemon_recovers_task_after_kill() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nlease_seconds=3\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    fs::write(
        agent.join("response.toml"),
        "response='ready'\ninput=100\ncache_read=50\ncache_write=10\noutput=5\ndelay_ms=2000\n",
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    let queued = Command::new(exe)
        .current_dir(root.path())
        .args(["enqueue", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        queued.status.success(),
        "{}",
        String::from_utf8_lossy(&queued.stderr)
    );
    let mut first = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let wait = |desired: &str| {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let status: String = db
                .query_row("SELECT status FROM tasks WHERE id=1", [], |r| r.get(0))
                .unwrap();
            if status == desired {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected {desired}, got {status}"
            );
            thread::sleep(Duration::from_millis(40));
        }
    };
    wait("running");
    first.kill().unwrap();
    first.wait().unwrap();
    let mut second = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait("completed");
    second.kill().unwrap();
    second.wait().unwrap();
    let (attempts, count): (i64, i64) = db
        .query_row(
            "SELECT attempts,(SELECT count(*) FROM ledger WHERE task_id=1) FROM tasks WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(count, 1);
    let status = Command::new(exe)
        .current_dir(root.path())
        .arg("status")
        .output()
        .unwrap();
    assert!(status.status.success());
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(
        text.contains("tester") && text.contains("completed"),
        "{text}"
    );
}

#[test]
fn active_lease_is_renewed_while_worker_runs() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nlease_seconds=2\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    fs::write(
        agent.join("response.toml"),
        "response='ready'\ninput=10\ncache_read=0\ncache_write=0\noutput=1\ndelay_ms=4500\n",
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    assert!(
        Command::new(exe)
            .current_dir(root.path())
            .args(["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let mut first = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut second = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let state: String = db
            .query_row("SELECT status FROM tasks WHERE id=1", [], |r| r.get(0))
            .unwrap();
        if state == "completed" {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    first.kill().unwrap();
    second.kill().unwrap();
    first.wait().unwrap();
    second.wait().unwrap();
    let (attempts, count): (i64, i64) = db
        .query_row(
            "SELECT attempts,(SELECT count(*) FROM ledger) FROM tasks WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((attempts, count), (1, 1));
}

/// Runs one slow fake attempt, freezes the daemon past its lease, optionally lets
/// another owner claim the task meanwhile, and reports what the daemon saved.
fn attempt_after_frozen_daemon(takeover: bool) -> (i64, String, i64, i64) {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nlease_seconds=1\n",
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
        "response='ready'\ninput=100\ncache_read=50\ncache_write=10\noutput=5\ndelay_ms=2000\n",
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    assert!(
        Command::new(exe)
            .current_dir(root.path())
            .args(["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let mut daemon = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    loop {
        let state: String = db
            .query_row("SELECT status FROM tasks", [], |r| r.get(0))
            .unwrap();
        if state == "running" {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        Command::new("kill")
            .args(["-STOP", &daemon.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    thread::sleep(Duration::from_secs(3));
    if takeover {
        db.execute(
            "UPDATE tasks SET lease_owner='other-daemon',lease_until=unixepoch()+60",
            [],
        )
        .unwrap();
    }
    thread::sleep(Duration::from_secs(1));
    assert!(
        Command::new("kill")
            .args(["-CONT", &daemon.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let count: i64 = db
            .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
            .unwrap();
        if count >= 1 || Instant::now() > deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Leave the daemon time to (wrongly) start a second attempt before stopping it.
    thread::sleep(Duration::from_millis(1500));
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let superseded: i64 = db
        .query_row(
            "SELECT superseded FROM turns ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    let attempts: i64 = db
        .query_row("SELECT attempts FROM tasks", [], |r| r.get(0))
        .unwrap();
    let ledger: i64 = db
        .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
        .unwrap();
    (superseded, status, attempts, ledger)
}

#[test]
fn expired_lease_still_held_by_the_daemon_accepts_the_result() {
    let (superseded, status, attempts, ledger) = attempt_after_frozen_daemon(false);
    assert_eq!(
        (superseded, status.as_str(), attempts, ledger),
        (0, "completed", 1, 1)
    );
}

#[test]
fn expired_lease_taken_by_another_owner_keeps_usage_as_superseded() {
    let (superseded, status, attempts, ledger) = attempt_after_frozen_daemon(true);
    assert_eq!(
        (superseded, status.as_str(), attempts, ledger),
        (1, "running", 1, 1)
    );
}

#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn daemon_kill_stops_worker_process_tree() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds=30\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='claude'\nmodel='fixture'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(
        &fake,
        "#!/bin/sh\ncat >/dev/null\nsleep 30.4217 &\necho $! > child.pid\nwait\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    assert!(
        Command::new(exe)
            .current_dir(root.path())
            .args(["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let mut daemon = Command::new(exe)
        .current_dir(root.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let pidfile = root.path().join("work/tester/child.pid");
    while !pidfile.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(pidfile.exists(), "the worker did not start");
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut alive;
    loop {
        // By command line: a sandboxed worker's pid belongs to its own namespace.
        alive = Command::new("pgrep")
            .args(["-f", "sleep 30.4217"])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !alive || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if alive {
        let _ = Command::new("pkill")
            .args(["-9", "-f", "sleep 30.4217"])
            .status();
    }
    assert!(!alive, "worker descendant survived daemon SIGKILL");
}

#[test]
fn expired_task_stops_at_configured_attempt_limit() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nmax_attempts=2\n",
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
        "response='ready'\ninput=10\ncache_read=0\ncache_write=0\noutput=1\n",
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    assert!(
        Command::new(exe)
            .current_dir(root.path())
            .args(["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.execute(
        "UPDATE tasks SET status='running',attempts=2,lease_owner='old',lease_until=0",
        [],
    )
    .unwrap();
    let mut daemon = Command::new(exe)
        .current_dir(root.path())
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut state;
    loop {
        state = db
            .query_row("SELECT status FROM tasks", [], |r| r.get::<_, String>(0))
            .unwrap();
        if state == "failed" || state == "completed" || Instant::now() > deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(state, "failed");
    let attempts: i64 = db
        .query_row("SELECT attempts FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(attempts, 2);
}

#[test]
fn invalid_agent_does_not_stop_daemon_and_enqueue_rejects_it() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let root = tempdir().unwrap();
    let good = root.path().join("agents/good");
    let bad = root.path().join("agents/bad");
    fs::create_dir_all(&good).unwrap();
    fs::create_dir_all(&bad).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\n",
    )
    .unwrap();
    fs::write(good.join("AGENTS.md"), "ok").unwrap();
    fs::write(
        good.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    fs::write(
        good.join("response.toml"),
        "response='ok'\ninput=1\ncache_read=0\ncache_write=0\noutput=1\n",
    )
    .unwrap();
    fs::write(
        bad.join("agent.toml"),
        "worker='nonexistent'\nmodel='bad'\n",
    )
    .unwrap();
    let execute = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap()
    };
    let invalid = execute(&["enqueue", "--agent", "bad", "hi"]);
    assert!(!invalid.status.success(), "invalid agent accepted");
    assert!(
        execute(&["enqueue", "--agent", "good", "hi"])
            .status
            .success()
    );
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("daemon")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let completed = loop {
        let db = Connection::open(root.path().join("falcon.db")).unwrap();
        let status: String = db
            .query_row("SELECT status FROM tasks WHERE agent='good'", [], |r| {
                r.get(0)
            })
            .unwrap();
        if status == "completed" {
            break true;
        }
        if daemon.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(30));
    };
    if daemon.try_wait().unwrap().is_none() {
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }
    assert!(completed, "invalid agent stopped other tasks");
    let status = execute(&["status"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.contains("bad") && text.contains("worker unavailable"),
        "{text}"
    );
}

#[test]
fn enqueue_rejects_agent_without_instructions() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\n",
    )
    .unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["enqueue", "--agent", "tester", "hi"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "agent without AGENTS.md accepted");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("AGENTS.md"), "{stderr}");
}
