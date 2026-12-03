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
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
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
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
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
        "database = 'falcon.db'\nagents_dir = 'agents'\n",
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
