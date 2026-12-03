#![cfg(all(feature = "worker-agy", unix))]

use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use tempfile::tempdir;

#[test]
fn agy_turn_records_each_usage_step_and_passes_agent_instructions() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n\n[sandbox]\nmode = 'off'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "TEST-INSTRUCTIONS-MARKER").unwrap();
    let fake = root.join("fake-agy");
    fs::write(&fake, r##"#!/bin/sh
case "$*" in *TEST-INSTRUCTIONS-MARKER*hello*) ;; *) exit 11;; esac
cat <<'EOF'
{"event":"step_update","step_update":{"step_index":1,"state":"DONE","usage":{"input_tokens":120,"output_tokens":8,"cache_read_tokens":20}}}
{"event":"step_update","step_update":{"step_index":2,"state":"DONE","usage":{"input_tokens":140,"output_tokens":6,"cache_read_tokens":40}}}
{"event":"result","result":{"status":"SUCCESS","response":"fixture response","usage":{"input_tokens":260,"output_tokens":14,"cache_read_tokens":60}}}
EOF
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'agy'\nmodel = 'fixture'\nbinary = '{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "fixture response"
    );
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let mut statement = db
        .prepare("SELECT input, cache_read, output, cache_write_reported FROM ledger ORDER BY id")
        .unwrap();
    let rows = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, vec![(120, 20, 8, 0), (140, 40, 6, 0)]);
}

#[test]
fn missing_step_usage_does_not_invent_ledger_data() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n\n[sandbox]\nmode = 'off'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let fake = root.join("fake-agy");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"ok\"}}'\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'agy'\nmodel = 'fixture'\nbinary = '{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not report per-step usage"));
    let db = Connection::open(root.join("falcon.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM ledger", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        db.query_row("SELECT status FROM tasks", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "failed"
    );
}

#[test]
fn failed_turn_preserves_usage_already_reported() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n\n[sandbox]\nmode = 'off'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let fake = root.join("fake-agy");
    fs::write(&fake, r##"#!/bin/sh
cat <<'EOF'
{"event":"step_update","step_update":{"step_index":1,"state":"DONE","usage":{"input_tokens":120,"output_tokens":8,"cache_read_tokens":20}}}
{"event":"result","result":{"status":"ERROR","response":"","error":"quota reached"}}
EOF
exit 3
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'agy'\nmodel = 'fixture'\nbinary = '{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("quota reached"));
    let db = Connection::open(root.join("falcon.db")).unwrap();
    assert_eq!(
        db.query_row("SELECT status FROM tasks", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "failed"
    );
    assert_eq!(
        db.query_row("SELECT input FROM ledger", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        120
    );
}

#[test]
fn daemon_preserves_failed_worker_steps_and_unknown_cache_in_report() {
    use std::{
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n\n[sandbox]\nmode = 'off'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let fake = root.join("fake-agy");
    fs::write(&fake, r##"#!/bin/sh
cat <<'EOF'
{"event":"step_update","step_update":{"step_index":1,"state":"DONE","usage":{"input_tokens":120,"output_tokens":8,"cache_read_tokens":20}}}
{"event":"step_update","step_update":{"step_index":2,"state":"DONE","usage":{"input_tokens":140,"output_tokens":6,"cache_read_tokens":40}}}
{"event":"result","result":{"status":"ERROR","response":"","error":"quota reached"}}
EOF
exit 3
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'agy'\nmodel = 'fixture'\nbinary = '{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_falcon");
    assert!(
        Command::new(exe)
            .current_dir(root)
            .args(["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let mut daemon = Command::new(exe)
        .current_dir(root)
        .arg("daemon")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut status;
    loop {
        status = db
            .query_row("SELECT status FROM tasks", [], |r| r.get::<_, String>(0))
            .unwrap();
        if status == "failed" || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(status, "failed");
    let values: (i64, i64, i64) = db
        .query_row(
            "SELECT count(*),sum(input),sum(cache_write_reported) FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(values, (2, 260, 0));
    let out = Command::new(exe)
        .current_dir(root)
        .arg("tokens")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("turn\t1\t260\t60\tunknown\t14"));
}

#[test]
fn agy_does_not_inherit_paid_provider_credentials() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        "database='falcon.db'\nagents_dir='agents'\n[sandbox]\nmode='off'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let fake = root.join("fake-agy");
    fs::write(&fake,r##"#!/bin/sh
test -z "$GEMINI_API_KEY$GOOGLE_API_KEY$GOOGLE_APPLICATION_CREDENTIALS$OPENAI_API_KEY$ANTHROPIC_API_KEY" || exit 9
printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":0}}}' '{"event":"result","result":{"status":"SUCCESS","response":"ok"}}'
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker='agy'\nmodel='fixture'\nbinary='{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .env("GEMINI_API_KEY", "example")
        .env("GOOGLE_API_KEY", "example")
        .env("GOOGLE_APPLICATION_CREDENTIALS", "example")
        .env("OPENAI_API_KEY", "example")
        .env("ANTHROPIC_API_KEY", "example")
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

type Row = (i64, i64, i64, i64, i64);

/// Runs one agy turn with a fixed event stream and returns success, stderr and ledger rows
/// as (input, cache_read, cache_write, output, input_interpreted).
fn agy_turn(model: &str, events: &[&str], timeout: u64) -> (bool, String, Vec<Row>) {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let agent = root.join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.join("falcon.toml"),
        format!("database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds={timeout}\n[sandbox]\nmode='off'\n"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(root.join("events.jsonl"), events.join("\n") + "\n").unwrap();
    let fake = root.join("fake-agy");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"$*\" > '{}'\ncat '{}'\n",
            root.join("args").display(),
            root.join("events.jsonl").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker='agy'\nmodel='{model}'\nbinary='{}'\n",
            fake.display()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let mut statement = db
        .prepare("SELECT input, cache_read, cache_write, output, input_interpreted FROM ledger ORDER BY id")
        .unwrap();
    let rows = statement
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<Vec<Row>, _>>()
        .unwrap();
    let args = fs::read_to_string(root.join("args")).unwrap_or_default();
    (
        output.status.success(),
        format!("{}{}", String::from_utf8_lossy(&output.stderr), args),
        rows,
    )
}

fn step(index: u32, input: i64, cache_read: i64, cache_write: Option<i64>, output: i64) -> String {
    let write = cache_write.map_or(String::new(), |v| format!(",\"cache_write_tokens\":{v}"));
    format!(
        "{{\"event\":\"step_update\",\"step_update\":{{\"step_index\":{index},\"state\":\"DONE\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output},\"cache_read_tokens\":{cache_read}{write}}}}}}}"
    )
}

const OK: &str = r#"{"event":"result","result":{"status":"SUCCESS","response":"ok"}}"#;

#[test]
fn claude_models_via_agy_add_cache_to_input_on_every_step() {
    let (a, b) = (
        step(1, 30000, 20000, Some(500), 40),
        step(2, 1453, 22847, None, 4),
    );
    let (success, stderr, rows) = agy_turn("claude-sonnet-5-5-low", &[&a, &b, OK], 30);
    assert!(success, "{stderr}");
    assert_eq!(
        rows,
        vec![(50500, 20000, 500, 40, 1), (24300, 22847, 0, 4, 1)]
    );
}

#[test]
fn other_models_switch_the_whole_turn_when_one_step_proves_cache_is_excluded() {
    let (a, b) = (
        step(1, 30000, 20000, None, 40),
        step(2, 1453, 22847, None, 4),
    );
    let (success, stderr, rows) = agy_turn("gemini-4-neon-low", &[&a, &b, OK], 30);
    assert!(success, "{stderr}");
    assert_eq!(
        rows,
        vec![(50000, 20000, 0, 40, 1), (24300, 22847, 0, 4, 1)]
    );
}

#[test]
fn other_models_keep_reported_input_when_cache_fits_inside_it() {
    let (a, b) = (step(1, 300, 200, Some(90), 40), step(2, 140, 40, None, 6));
    let (success, stderr, rows) = agy_turn("gemini-4-neon-low", &[&a, &b, OK], 30);
    assert!(success, "{stderr}");
    assert_eq!(rows, vec![(300, 200, 90, 40, 0), (140, 40, 0, 6, 0)]);
}

#[test]
fn cache_write_beyond_uncached_input_is_counted_not_rejected() {
    let a = step(1, 300, 200, Some(150), 40);
    let (success, stderr, rows) = agy_turn("gemini-4-neon-low", &[&a, OK], 30);
    assert!(success, "{stderr}");
    assert_eq!(rows, vec![(650, 200, 150, 40, 1)]);
}

#[test]
fn invalid_step_is_reported_and_the_other_steps_are_kept() {
    let a = step(1, 120, 20, None, 8);
    let bad = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","usage":{"input_tokens":50}}}"#;
    let c = step(3, 140, 40, None, 6);
    let (success, stderr, rows) = agy_turn("gemini-4-neon-low", &[&a, bad, &c, OK], 30);
    assert!(!success);
    assert!(stderr.contains("step 2"), "{stderr}");
    assert_eq!(rows, vec![(120, 20, 0, 8, 0), (140, 40, 0, 6, 0)]);
}

#[test]
fn agy_print_timeout_ends_before_the_supervisor_kills_it() {
    let a = step(1, 10, 0, None, 1);
    let (success, args, _) = agy_turn("gemini-4-neon-low", &[&a, OK], 100);
    assert!(success, "{args}");
    assert!(args.contains("--print-timeout 90s"), "{args}");
}
