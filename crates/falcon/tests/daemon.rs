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
        "database='falcon.db'\nagents_dir='agents'\n",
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
        "database='falcon.db'\nagents_dir='agents'\n",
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
