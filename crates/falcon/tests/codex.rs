#![cfg(all(feature = "core", feature = "worker-codex", unix))]

use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use tempfile::tempdir;

/// The Codex worker runs only under Bubblewrap (Linux): Seatbelt cannot give
/// it a private copy of `~/.codex`, so on macOS these tests choose
/// `[sandbox] mode = "off"`, as a macOS user must.
#[cfg(target_os = "macos")]
const SANDBOX: &str = "\n[sandbox]\nmode = 'off'\n";
#[cfg(not(target_os = "macos"))]
const SANDBOX: &str = "";

#[test]
fn codex_app_server_provides_response_instructions_and_full_usage() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\n{SANDBOX}"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Say BLUE").unwrap();
    let server = root.path().join("server");
    fs::write(&server, r##"#!/usr/bin/env python3
import json,sys
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); assert msg['method']=='initialize'; send({'id':msg['id'],'result':{}})
msg=read(); assert msg['method']=='initialized'
msg=read(); assert msg['method']=='thread/start'; assert msg['params']['developerInstructions']=='Say BLUE'
send({'id':msg['id'],'result':{'thread':{'id':'thread1'},'model':'resolved-model'}})
msg=read(); assert msg['method']=='turn/start'; assert msg['params']['input'][0]['text']=='hello'
send({'id':msg['id'],'result':{'turn':{'id':'turn1'}}})
send({'method':'item/completed','params':{'threadId':'thread1','turnId':'turn1','item':{'type':'agentMessage','text':'BLUE','phase':'final_answer'}}})
for total in [40,100]:
 send({'method':'thread/tokenUsage/updated','params':{'threadId':'thread1','turnId':'turn1','tokenUsage':{'total':{'inputTokens':total,'cachedInputTokens':20,'cacheWriteInputTokens':5,'outputTokens':7}}}})
send({'method':'turn/completed','params':{'threadId':'thread1','turn':{'id':'turn1','status':'completed'}}})
"##).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'codex'\nmodel = 'fixture'\ncommand = '{}'\n",
            server.display()
        ),
    )
    .unwrap();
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
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "BLUE");
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let usage: (i64, i64, i64, i64, String, String) = db
        .query_row(
            "SELECT input,cache_read,cache_write,output,worker,model FROM ledger",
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
    assert_eq!(
        usage,
        (100, 20, 5, 7, "codex".into(), "resolved-model".into())
    );
}

#[test]
fn codex_missing_usage_fails_without_inventing_ledger_tokens() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\n{SANDBOX}"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let server = root.path().join("server");
    fs::write(&server, r##"#!/usr/bin/env python3
import json,sys
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); send({'id':msg['id'],'result':{}})
read()
msg=read(); send({'id':msg['id'],'result':{'thread':{'id':'t'},'model':'fixture'}})
msg=read(); send({'id':msg['id'],'result':{'turn':{'id':'u'}}})
send({'method':'item/completed','params':{'threadId':'t','turnId':'u','item':{'type':'agentMessage','text':'hello'}}})
send({'method':'turn/completed','params':{'threadId':'t','turn':{'id':'u','status':'completed'}}})
"##).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'codex'\nmodel = 'fixture'\ncommand = '{}'\n",
            server.display()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("without token usage"));
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let status: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM ledger", [], |r| r.get(0))
        .unwrap();
    assert_eq!((status, count), ("failed".into(), 0));
}

#[test]
fn codex_failed_turn_keeps_usage_with_unknown_cache_write() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database='falcon.db'\nagents_dir='agents'\n{SANDBOX}"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let server = root.path().join("server");
    fs::write(&server,r##"#!/usr/bin/env python3
import json,sys
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); send({'id':msg['id'],'result':{}})
read()
msg=read(); send({'id':msg['id'],'result':{'thread':{'id':'t'},'model':'fixture'}})
msg=read(); send({'id':msg['id'],'result':{'turn':{'id':'u'}}})
send({'method':'thread/tokenUsage/updated','params':{'threadId':'t','tokenUsage':{'total':{'inputTokens':5000,'cachedInputTokens':200,'outputTokens':900}}}})
send({'method':'turn/completed','params':{'threadId':'t','turn':{'id':'u','status':'failed','error':'fixture error'}}})
"##).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker='codex'\nmodel='fixture'\ncommand='{}'\n",
            server.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let row:(String,i64,i64,i64)=db.query_row("SELECT tasks.status,ledger.input,ledger.output,ledger.cache_write_reported FROM tasks JOIN ledger ON ledger.task_id=tasks.id",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(row, ("failed".into(), 5000, 900, 0));
}

fn codex_after_usage(tail: &str, timeout: u64) -> (bool, Option<(String, i64, i64)>) {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!(
            "database='falcon.db'\nagents_dir='agents'\nworker_timeout_seconds={timeout}\n{SANDBOX}"
        ),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let server = root.path().join("server");
    fs::write(&server, format!(r##"#!/usr/bin/env python3
import json,sys,time
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); send({{'id':msg['id'],'result':{{}}}})
read()
msg=read(); send({{'id':msg['id'],'result':{{'thread':{{'id':'t'}},'model':'fixture'}}}})
msg=read(); send({{'id':msg['id'],'result':{{'turn':{{'id':'u'}}}}}})
send({{'method':'thread/tokenUsage/updated','params':{{'threadId':'t','tokenUsage':{{'total':{{'inputTokens':700,'cachedInputTokens':100,'cacheWriteInputTokens':50,'outputTokens':30}}}}}}}})
{tail}
"##)).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker='codex'\nmodel='fixture'\ncommand='{}'\n",
            server.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let row = db
        .query_row(
            "SELECT tasks.status,ledger.input,ledger.output FROM tasks JOIN ledger ON ledger.task_id=tasks.id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    (out.status.success(), row)
}

#[test]
fn codex_timeout_keeps_usage_already_received() {
    let (success, row) = codex_after_usage("time.sleep(30)", 1);
    assert!(!success);
    assert_eq!(row, Some(("failed".into(), 700, 30)));
}

#[test]
fn codex_unsupported_interaction_keeps_usage_already_received() {
    let (success, row) = codex_after_usage(
        "send({'id':99,'method':'item/commandExecution/requestApproval','params':{'threadId':'t'}})\ntime.sleep(30)",
        20,
    );
    assert!(!success);
    assert_eq!(row, Some(("failed".into(), 700, 30)));
}

#[test]
fn codex_failed_turn_without_usage_reports_the_turn_error() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database='falcon.db'\nagents_dir='agents'\n{SANDBOX}"),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    let server = root.path().join("server");
    fs::write(&server, r##"#!/usr/bin/env python3
import json,sys
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
msg=read(); send({'id':msg['id'],'result':{}})
read()
msg=read(); send({'id':msg['id'],'result':{'thread':{'id':'t'},'model':'fixture'}})
msg=read(); send({'id':msg['id'],'result':{'turn':{'id':'u'}}})
send({'method':'turn/completed','params':{'threadId':'t','turn':{'id':'u','status':'failed','error':{'message':'limit','codexErrorInfo':'usageLimitExceeded'}}}})
"##).unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker='codex'\nmodel='fixture'\ncommand='{}'\n",
            server.display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("usageLimitExceeded"), "{stderr}");
}

/// On macOS `auto` picks Seatbelt, which refuses the Codex worker before it
/// starts; the message tells the user what to do.
#[cfg(target_os = "macos")]
#[test]
fn codex_is_refused_under_seatbelt() {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n[sandbox]\nmode = 'auto'\n",
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Say BLUE").unwrap();
    let server = root.path().join("server");
    fs::write(&server, "#!/bin/sh\ntouch started\nexit 1\n").unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!(
            "worker = 'codex'\nmodel = 'gpt-test'\ncommand = '{}'\n",
            server.display()
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["run", "--agent", "tester", "hi"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("the codex worker needs Bubblewrap"),
        "{stderr}"
    );
    assert!(!root.path().join("started").exists());
    assert!(!root.path().join("work/tester/started").exists());
}
