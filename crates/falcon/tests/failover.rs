#![cfg(all(
    unix,
    feature = "worker-fake",
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use rusqlite::Connection;
use tempfile::{TempDir, tempdir};

/// A Falcon root with one agent whose primary worker is `primary` (agent.toml lines)
/// and whose failover entries are fake workers answering from fixtures.
struct Setup {
    root: TempDir,
}

impl Setup {
    fn new(primary: &str, fallbacks: &[&str]) -> Self {
        let root = tempdir().unwrap();
        let agent = root.path().join("agents/tester");
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir_all(root.path().join("bin")).unwrap();
        fs::write(
            root.path().join("falcon.toml"),
            "database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds=20\n",
        )
        .unwrap();
        fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
        let mut toml = format!("{primary}\n");
        for (i, fixture) in fallbacks.iter().enumerate() {
            let file = format!("fallback{i}.toml");
            fs::write(agent.join(&file), fixture).unwrap();
            toml.push_str(&format!(
                "\n[[failover]]\nworker='fake'\nmodel='backup-{i}'\nresponse_file='{file}'\n"
            ));
        }
        fs::write(agent.join("agent.toml"), toml).unwrap();
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.path().join("bin").join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn falcon(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .current_dir(self.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path().join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .args(args);
        command
    }

    fn run(&self) -> Output {
        self.falcon(&["run", "--agent", "tester", "hello"])
            .output()
            .unwrap()
    }

    fn db(&self) -> Connection {
        Connection::open(self.path().join("falcon.db")).unwrap()
    }

    /// (worker, model, quota_exhausted) per turn, in order.
    fn turns(&self) -> Vec<(String, String, i64)> {
        let db = self.db();
        let mut q = db
            .prepare("SELECT worker, model, quota_exhausted FROM turns ORDER BY id")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// (worker, model, input) per ledger row, in order.
    fn ledger(&self) -> Vec<(String, String, i64)> {
        let db = self.db();
        let mut q = db
            .prepare("SELECT worker, model, input FROM ledger ORDER BY id")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn task_status(&self) -> String {
        self.db()
            .query_row("SELECT status FROM tasks", [], |r| r.get(0))
            .unwrap()
    }
}

const BACKUP: &str = "response='from backup'\ninput=40\ncache_read=0\ncache_write=0\noutput=3\n";
const BACKUP_QUOTA: &str =
    "response=''\ninput=0\ncache_read=0\ncache_write=0\noutput=0\nquota_exhausted=true\n";

/// Stream emitted by Claude Code 2.1.335 when the subscription limit is hit: a
/// rejected rate_limit_event, a synthetic assistant message with error "rate_limit",
/// and an error result.
const CLAUDE_LIMIT: &str = r##"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1796320000,"rateLimitType":"five_hour","isUsingOverage":false}}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"You have hit your limit"}]},"error":"rate_limit"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"result":"You have hit your limit","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}'
exit 1
"##;

#[test]
fn claude_usage_limit_moves_the_task_to_the_next_worker() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[BACKUP]);
    setup.script("claude", CLAUDE_LIMIT);
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "from backup");
    assert_eq!(setup.task_status(), "completed");
    assert_eq!(
        setup.turns(),
        vec![
            ("claude".into(), "haiku".into(), 1),
            ("fake".into(), "backup-0".into(), 0)
        ]
    );
    assert_eq!(
        setup.ledger(),
        vec![
            ("claude".into(), "haiku".into(), 0),
            ("fake".into(), "backup-0".into(), 40)
        ]
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("quota"));
}

#[test]
fn claude_error_that_is_not_a_quota_does_not_fail_over() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[BACKUP]);
    setup.script(
        "claude",
        r##"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"type":"result","is_error":true,"result":"tool crashed","usage":{"input_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":2}}'
exit 1
"##,
    );
    let out = setup.run();
    assert!(!out.status.success());
    assert_eq!(setup.task_status(), "failed");
    assert_eq!(setup.turns(), vec![("claude".into(), "haiku".into(), 0)]);
}

fn codex_server(error_info: &str) -> String {
    format!(
        r##"#!/usr/bin/env python3
import json,sys
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); send({{'id':msg['id'],'result':{{}}}})
read()
msg=read(); send({{'id':msg['id'],'result':{{'thread':{{'id':'t'}},'model':'gpt-fixture'}}}})
msg=read(); send({{'id':msg['id'],'result':{{'turn':{{'id':'u'}}}}}})
send({{'method':'turn/completed','params':{{'threadId':'t','turn':{{'id':'u','status':'failed','error':{{'message':'limit','codexErrorInfo':{error_info}}}}}}}}})
"##
    )
}

fn codex_setup(error_info: &str) -> Setup {
    let setup = Setup::new(
        "worker='codex'\nmodel='gpt-fixture'\ncommand='SERVER'",
        &[BACKUP],
    );
    let server = setup.script("codex-server", &codex_server(error_info));
    let toml = setup.path().join("agents/tester/agent.toml");
    let text =
        fs::read_to_string(&toml)
            .unwrap()
            .replacen("SERVER", &server.display().to_string(), 1);
    // The Codex worker runs only under Bubblewrap: on macOS `auto` picks
    // Seatbelt, which refuses it, so the test turns the sandbox off there, as
    // a macOS user must.
    if cfg!(target_os = "macos") {
        let config = setup.path().join("falcon.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{text}\n[sandbox]\nmode = 'off'\n")).unwrap();
    }
    fs::write(toml, text).unwrap();
    setup
}

#[test]
fn codex_usage_limit_moves_the_task_to_the_next_worker() {
    let setup = codex_setup("'usageLimitExceeded'");
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "from backup");
    assert_eq!(
        setup.turns(),
        vec![
            ("codex".into(), "gpt-fixture".into(), 1),
            ("fake".into(), "backup-0".into(), 0)
        ]
    );
    // Codex reported no usage for the refused turn: nothing is invented.
    assert_eq!(setup.ledger(), vec![("fake".into(), "backup-0".into(), 40)]);
}

#[test]
fn codex_http_429_moves_the_task_to_the_next_worker() {
    let setup = codex_setup("{'responseStreamConnectionFailed':{'httpStatusCode':429}}");
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(setup.turns()[0], ("codex".into(), "gpt-fixture".into(), 1));
}

#[test]
fn codex_other_failure_does_not_fail_over() {
    let setup = codex_setup("'contextWindowExceeded'");
    let out = setup.run();
    assert!(!out.status.success());
    assert_eq!(setup.task_status(), "failed");
    assert!(setup.ledger().is_empty());
}

/// Output captured from agy 1.5.23 on an exhausted Gemini quota (ids removed).
const AGY_QUOTA: &str = r##"#!/bin/sh
cat <<'EOF'
{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"result","result":{"status":"ERROR","response":"","error":"Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 114h29m30s.","num_turns":1,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"finished_reason":"error"}}
EOF
echo 'error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 114h29m30s.' >&2
echo 'AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true}' >&2
exit 3
"##;

#[test]
fn agy_resource_exhausted_moves_the_task_to_the_next_worker() {
    let setup = Setup::new("worker='agy'\nmodel='gemini-4-neon-low'", &[BACKUP]);
    let agy = setup.script("fake-agy", AGY_QUOTA);
    let toml = setup.path().join("agents/tester/agent.toml");
    let text = fs::read_to_string(&toml).unwrap().replacen(
        "model='gemini-4-neon-low'",
        &format!("model='gemini-4-neon-low'\nbinary='{}'", agy.display()),
        1,
    );
    fs::write(toml, text).unwrap();
    // agy runs only unconfined (it signs in through the desktop keyring).
    let config = setup.path().join("falcon.toml");
    let base = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{base}[sandbox]\nmode='off'\n")).unwrap();
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        setup.turns(),
        vec![
            ("agy".into(), "gemini-4-neon-low".into(), 1),
            ("fake".into(), "backup-0".into(), 0)
        ]
    );
}

#[test]
fn every_worker_out_of_quota_fails_the_task() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[BACKUP_QUOTA]);
    setup.script("claude", CLAUDE_LIMIT);
    let out = setup.run();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("every worker is out of quota"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(setup.task_status(), "failed");
    assert_eq!(setup.turns().len(), 2);
}

#[test]
fn daemon_fails_over_and_status_shows_the_switch() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[BACKUP]);
    setup.script("claude", CLAUDE_LIMIT);
    assert!(
        setup
            .falcon(&["enqueue", "--agent", "tester", "hello"])
            .status()
            .unwrap()
            .success()
    );
    let mut daemon = setup
        .falcon(&["daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let done = setup.path().join("falcon.db").exists()
            && setup
                .db()
                .query_row("SELECT status FROM tasks", [], |r| r.get::<_, String>(0))
                .is_ok_and(|s| s != "queued" && s != "running");
        if done {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(setup.task_status(), "completed");
    let attempts: i64 = setup
        .db()
        .query_row("SELECT attempts FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(attempts, 1);
    let status = setup.falcon(&["status"]).output().unwrap();
    let text = String::from_utf8(status.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap(),
        "task\tagent\tstatus\tattempts\tworker\tfailover\toverage"
    );
    assert_eq!(
        lines.next().unwrap(),
        "1\ttester\tcompleted\t1\tfake/backup-0\tclaude/haiku quota\t-"
    );
}

#[test]
fn invalid_failover_worker_is_rejected_before_first_worker_runs() {
    let setup = Setup::new(
        "worker='fake'\nmodel='fake'\nresponse_file='fallback0.toml'",
        &[BACKUP],
    );
    let path = setup.path().join("agents/tester/agent.toml");
    let toml = fs::read_to_string(&path).unwrap().replace(
        "worker='fake'\nmodel='backup-0'",
        "worker='nope'\nmodel='backup-0'",
    );
    fs::write(path, toml).unwrap();
    let out = setup.run();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("worker unavailable: nope"));
    if setup.path().join("falcon.db").exists() {
        assert!(setup.turns().is_empty());
    }
}

#[test]
fn claude_quota_without_result_fails_over() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[BACKUP]);
    setup.script("claude", "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\"}}'\nexit 1\n");
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "from backup");
    assert_eq!(setup.turns()[0].2, 1);
}

#[test]
fn claude_paid_overage_is_in_ledger_stderr_and_status() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[]);
    setup.script("claude", r##"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","isUsingOverage":true}}'
printf '%s\n' '{"type":"result","is_error":false,"result":"ok","usage":{"input_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}'
"##);
    let out = setup.run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("overage"));
    let flag: i64 = setup
        .db()
        .query_row("SELECT overage FROM ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!(flag, 1);
    let status = setup.falcon(&["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("overage"));
}

#[test]
fn invalid_failover_is_excluded_and_listed_in_status() {
    let setup = Setup::new(
        "worker='fake'\nmodel='fake'\nresponse_file='fallback0.toml'",
        &[BACKUP],
    );
    let path = setup.path().join("agents/tester/agent.toml");
    let toml = fs::read_to_string(&path).unwrap().replace(
        "worker='fake'\nmodel='backup-0'",
        "worker='nope'\nmodel='backup-0'",
    );
    fs::write(path, toml).unwrap();
    let out = setup
        .falcon(&["enqueue", "--agent", "tester", "hi"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("worker unavailable: nope"));
    let status = setup.falcon(&["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("worker unavailable: nope"));
}

#[test]
fn claude_overage_is_recorded_if_worker_ends_without_result() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[]);
    setup.script("claude", "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"allowed\",\"isUsingOverage\":true}}'\nexit 1\n");
    let out = setup.run();
    assert!(!out.status.success());
    let flag: i64 = setup
        .db()
        .query_row("SELECT overage FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(flag, 1);
    let status = setup.falcon(&["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("overage"));
}

#[test]
fn claude_overage_survives_invalid_later_output() {
    let setup = Setup::new("worker='claude'\nmodel='haiku'", &[]);
    setup.script("claude", "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"allowed\",\"isUsingOverage\":true}}' 'invalid-json'\nexit 1\n");
    let out = setup.run();
    assert!(!out.status.success());
    let flag: i64 = setup
        .db()
        .query_row("SELECT overage FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(flag, 1);
    let status = setup.falcon(&["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("overage"));
}
