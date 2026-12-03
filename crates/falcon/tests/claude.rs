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
cat > prompt.txt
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
        .args(["run", "--agent", "tester", "--dangerously-skip-permissions"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "zebra");
    let args = fs::read_to_string(root.path().join("work/tester/arguments.txt")).unwrap();
    assert!(args.contains("Reply with the word zebra."));
    assert!(args.contains("--system-prompt\n"));
    assert!(args.contains("--strict-mcp-config\n"));
    assert!(!args.lines().any(|arg| arg == "--bare"));
    assert!(
        !args
            .lines()
            .any(|arg| arg == "--dangerously-skip-permissions")
    );
    assert_eq!(
        fs::read_to_string(root.path().join("work/tester/prompt.txt")).unwrap(),
        "--dangerously-skip-permissions"
    );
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

#[test]
fn failed_claude_turn_preserves_reported_usage() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='claude'\nmodel='fixture'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(&fake,"#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"result\",\"is_error\":true,\"result\":\"failed\",\"usage\":{\"input_tokens\":5000,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"output_tokens\":900}}'\nexit 1\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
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
    assert!(!out.status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let row:(String,i64,i64)=db.query_row("SELECT tasks.status,ledger.input,ledger.output FROM tasks JOIN ledger ON ledger.task_id=tasks.id",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(row, ("failed".into(), 5000, 900));
}

#[test]
fn worker_timeout_stops_a_hanging_process() {
    use std::{
        thread,
        time::{Duration, Instant},
    };
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds=1\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='claude'\nmodel='fixture'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(&fake, "#!/bin/sh\ncat >/dev/null\nsleep 4\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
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
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut status;
    loop {
        status = child.try_wait().unwrap();
        if status.is_some() || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(status.is_some(), "worker did not time out");
    assert!(!status.unwrap().success());
}

#[test]
fn claude_failure_keeps_bounded_stderr_in_error() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "x").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker = 'claude'\nmodel = 'fixture-model'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(
        &fake,
        "#!/bin/sh\ncat >/dev/null\nhead -c 10000 /dev/zero | tr '\\0' 'a' >&2\necho 'quota exhausted' >&2\nexit 1\n",
    )
    .unwrap();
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("quota exhausted"), "{stderr}");
    assert!(stderr.len() < 4096, "stderr not bounded: {}", stderr.len());
}

#[cfg(unix)]
fn claude_fixture(script: &str, timeout: u64) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds={timeout}\n"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='claude'\nmodel='fixture'\n",
    )
    .unwrap();
    let fake = root.path().join("claude");
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    root
}

#[cfg(unix)]
fn run_with_limit(
    root: &std::path::Path,
    limit: std::time::Duration,
) -> Option<std::process::Output> {
    use std::{io::Read, thread, time::Instant};
    let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(["run", "--agent", "tester", "hello"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + limit;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
    let status = child.wait().unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    Some(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn kill_pidfile(root: &std::path::Path) {
    // A sandboxed worker writes the pid of its own PID namespace: kill only a
    // process that is really one of the fixture's sleepers.
    if let Ok(pid) = fs::read_to_string(root.join("work/tester/escaped.pid")) {
        let cmdline = fs::read(format!("/proc/{}/cmdline", pid.trim())).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains("sleep") {
            let _ = Command::new("kill").args(["-9", pid.trim()]).status();
        }
    }
    let _ = Command::new("pkill")
        .args(["-9", "-f", "sleep 61.4207|time.sleep\\(60\\)"])
        .status();
}

#[cfg(unix)]
#[test]
fn timeout_holds_when_a_descendant_leaves_the_group_with_output_open() {
    let root = claude_fixture(
        "#!/bin/sh\ncat >/dev/null\npython3 -c 'import os,time; os.setsid(); open(\"escaped.pid\",\"w\").write(str(os.getpid())); time.sleep(60)' &\nwhile [ ! -s escaped.pid ]; do sleep 0.02; done\nsleep 60\n",
        1,
    );
    let out = run_with_limit(root.path(), std::time::Duration::from_secs(8));
    kill_pidfile(root.path());
    let out = out.expect("falcon run stayed blocked on the worker output");
    assert!(!out.status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "failed");
}

#[cfg(unix)]
#[test]
fn finished_turn_is_not_held_by_a_descendant_that_keeps_output_open() {
    let root = claude_fixture(
        r##"#!/bin/sh
cat >/dev/null
python3 -c 'import os,time; os.setsid(); open("escaped.pid","w").write(str(os.getpid())); time.sleep(60)' &
while [ ! -s escaped.pid ]; do sleep 0.02; done
printf '%s\n' '{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}'
"##,
        30,
    );
    let out = run_with_limit(root.path(), std::time::Duration::from_secs(8));
    kill_pidfile(root.path());
    let out = out.expect("falcon run waited for a descendant after the worker finished");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
}

#[cfg(unix)]
#[test]
fn group_members_left_after_a_normal_exit_are_stopped() {
    let root = claude_fixture(
        r##"#!/bin/sh
cat >/dev/null
sleep 61.4207 >/dev/null 2>&1 &
echo $! > escaped.pid
printf '%s\n' '{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}'
"##,
        30,
    );
    let out = run_with_limit(root.path(), std::time::Duration::from_secs(8)).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Found by its command line: inside a sandbox with its own PID namespace the
    // pid the worker saw means nothing out here.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut alive = true;
    while alive && std::time::Instant::now() < deadline {
        alive = Command::new("pgrep")
            .args(["-f", "sleep 61.4207"])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    kill_pidfile(root.path());
    assert!(!alive, "worker group member survived a finished turn");
}

#[cfg(unix)]
#[test]
fn inherited_ignored_sigchld_does_not_hang_run() {
    use std::{
        os::unix::process::CommandExt,
        thread,
        time::{Duration, Instant},
    };
    let root = claude_fixture(
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"result\",\"is_error\":false,\"result\":\"done\",\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}'\n",
        30,
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
    command
        .current_dir(root.path())
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.path().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(["run", "--agent", "tester", "hello"]);
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(status.expect("falcon hung with SIGCHLD ignored").success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "completed");
}
