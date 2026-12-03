#![cfg(all(unix, feature = "worker-claude"))]

use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use tempfile::tempdir;

#[test]
fn claude_worker_passes_instructions_and_records_full_input() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Reply with the word zebra.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'claude'\nmodel = 'fixture-model'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(&fake, r##"#!/bin/sh
printf '%s\n' "$@" > arguments.txt
printf '%s\n' '{"type":"assistant","message":{"id":"a","usage":{"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4},"content":[{"type":"text","text":"zebra"}]}}'
printf '%s\n' '{"type":"result","is_error":false,"result":"zebra","usage":{"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4,"output_tokens":5}}'
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "zebra");
    let args = fs::read_to_string(root.path().join("arguments.txt")).unwrap();
    assert!(args.contains("Reply with the word zebra."));
    assert!(args.contains("--system-prompt\n"));
    assert!(args.contains("--strict-mcp-config\n"));
    assert!(!args.lines().any(|arg| arg == "--bare"));
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let row: (i64, i64, i64, i64, String, String) = db
        .query_row(
            "SELECT input, cache_read, cache_write, output, worker, model FROM ledger",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, (9, 3, 4, 5, "claude".into(), "fixture-model".into()));
}

#[test]
fn missing_usage_fails_the_task_instead_of_fabricating_counts() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Reply briefly.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'claude'\nmodel = 'fixture-model'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"result\",\"is_error\":false,\"result\":\"hello\"}'\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    let ledger: i64 = db
        .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(ledger, 0);
}
