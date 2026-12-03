#![cfg(all(feature = "core", feature = "worker-fake"))]

use std::{fs, process::Command};

use rusqlite::Connection;
use tempfile::tempdir;

#[test]
fn run_saves_a_task_turn_and_full_price_ledger() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'fake'\nmodel = 'fixture-model'\nresponse_file = 'response.toml'\n",
    )
    .unwrap();
    fs::write(agent.join("response.toml"), "response = 'Hello from the fake worker'\ninput = 120\ncache_read = 80\ncache_write = 20\noutput = 12\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Hello from the fake worker"
    );

    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let task: (String, String, String) = db
        .query_row("SELECT agent, prompt, status FROM tasks", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(task, ("tester".into(), "hello".into(), "completed".into()));
    let turn: (String, String) = db
        .query_row("SELECT prompt, response FROM turns", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(turn, ("hello".into(), "Hello from the fake worker".into()));
    let ledger: (i64, i64, i64, i64, String, String, String, i64, String) = db.query_row("SELECT input, cache_read, cache_write, output, worker, model, agent, task_id, ts FROM ledger", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))).unwrap();
    assert_eq!(
        (&ledger.0, &ledger.1, &ledger.2, &ledger.3),
        (&120, &80, &20, &12)
    );
    assert_eq!(
        (&*ledger.4, &*ledger.5, &*ledger.6, ledger.7),
        ("fake", "fixture-model", "tester", 1)
    );
    assert!(!ledger.8.is_empty());
}

#[test]
fn ledger_failure_marks_task_failed_without_saving_a_partial_turn() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'fake'\nmodel = 'fixture-model'\nresponse_file = 'response.toml'\n",
    )
    .unwrap();
    fs::write(
        agent.join("response.toml"),
        "response = 'ok'\ninput = 3\ncache_read = 1\ncache_write = 1\noutput = 1\n",
    )
    .unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .args(["run", "--agent", "tester", "hello"])
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.execute_batch("CREATE TRIGGER reject_ledger BEFORE INSERT ON ledger BEGIN SELECT RAISE(ABORT, 'ledger unavailable'); END;").unwrap();
    let failed = run();
    assert!(!failed.status.success());
    let status: String = db
        .query_row("SELECT status FROM tasks WHERE id = 2", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "failed");
    let turns: i64 = db
        .query_row("SELECT count(*) FROM turns WHERE task_id = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(turns, 0);
}

#[test]
fn missing_agent_instructions_prevent_the_run() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'fake'\nmodel = 'fixture-model'\nresponse_file = 'response.toml'\n",
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!root.path().join("falcon.db").exists());
    // M32-2: the error names the missing file, like `enqueue` does.
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("agents/tester/AGENTS.md"), "{stderr}");
}

#[test]
fn fake_worker_failure_is_recorded_without_a_ledger_entry() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'fake'\nmodel = 'fixture-model'\nresponse_file = 'missing.toml'\n",
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(count, 0);
}
