#![cfg(all(
    unix,
    feature = "mcp",
    feature = "worker-claude",
    feature = "worker-agy"
))]
use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tempfile::tempdir;

fn fixture(fallback: &str) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nmcp=true\nworker_timeout_seconds=10\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!("worker='claude'\nmodel='primary'\n[[failover]]\n{fallback}\n"),
    )
    .unwrap();
    root
}
fn executable(root: &Path, name: &str, body: &str) {
    let path = root.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
fn run(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(args)
        .output()
        .unwrap()
}
const CLAUDE_SCRIPT: &str = r##"#!/bin/sh
printf '%s\n' "$*" >> args.log
cat >/dev/null
if [ ! -f called ]; then
touch called
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}' '{"type":"result","is_error":true,"result":"quota","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}'
else
printf '%s\n' '{"type":"result","is_error":false,"result":"ok","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}'
fi
"##;

#[test]
fn failover_keeps_mcp_for_each_supported_worker() {
    let root = fixture("worker='claude'\nmodel='backup'");
    executable(root.path(), "claude", CLAUDE_SCRIPT);
    let output = run(root.path(), &["run", "--agent", "tester", "hello"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let args = fs::read_to_string(root.path().join("args.log")).unwrap();
    assert_eq!(args.lines().count(), 2);
    assert!(
        args.lines()
            .all(|line| line.contains("--restricted") && line.contains("__mcp")),
        "{args}"
    );
}

#[test]
fn unsupported_fallback_needs_explicit_mcp_opt_out() {
    let root = fixture("worker='agy'\nmodel='default'");
    executable(root.path(), "claude", CLAUDE_SCRIPT);
    executable(root.path(), "agy", "#!/bin/sh\nexit 1\n");
    let output = run(root.path(), &["run", "--agent", "tester", "hello"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("mcp"));
    assert!(
        !root.path().join("called").exists(),
        "worker started before config validation"
    );
}

#[test]
fn explicit_mcp_opt_out_is_recorded_and_visible() {
    let root = fixture("worker='agy'\nmodel='default'\nmcp=false");
    executable(root.path(), "claude", CLAUDE_SCRIPT);
    executable(
        root.path(),
        "agy",
        "#!/bin/sh\nprintf '%s\\n' '{\"event\":\"step_update\",\"step_update\":{\"state\":\"DONE\",\"step_index\":0,\"usage\":{\"input_tokens\":1,\"cache_read_tokens\":0,\"output_tokens\":1}}}' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"done\"}}'\n",
    );
    let output = run(root.path(), &["run", "--agent", "tester", "hello"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let flag: i64 = db
        .query_row(
            "SELECT mcp_enabled FROM ledger WHERE worker='agy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(flag, 0);
    let status = run(root.path(), &["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("mcp off"));
}

#[test]
fn daemon_rejects_unsupported_mcp_fallback_at_startup() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let root = fixture("worker='agy'\nmodel='default'");
    let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("daemon")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(!status.success());
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("daemon accepted unsupported MCP fallback");
        }
        thread::sleep(Duration::from_millis(10));
    }
}
