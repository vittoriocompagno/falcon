#![cfg(all(feature = "worker-loop", feature = "core"))]
use rusqlite::Connection;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    thread,
};
use tempfile::tempdir;

#[test]
fn idle_session_is_compacted_and_original_turns_remain_reconstructible() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for i in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buffer = Vec::new();
            let header_end = loop {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buffer[..header_end]);
            let length: usize = headers
                .lines()
                .find_map(|s| {
                    s.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            while buffer.len() < header_end + length {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                buffer.extend_from_slice(&chunk[..n]);
            }
            requests
                .push(String::from_utf8(buffer[header_end..header_end + length].to_vec()).unwrap());
            let (answer, input) = match i {
                0 => ("first answer", 40000),
                1 => ("short summary", 40000),
                _ => ("second answer", 10),
            };
            let body = format!(
                r#"{{"choices":[{{"message":{{"content":"{answer}"}}}}],"usage":{{"prompt_tokens":{input},"completion_tokens":2}}}}"#
            );
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
        requests
    });
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(root.path().join("falcon.toml"),format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='test-model'\nidle_seconds=900\nidle_tokens=32000\n")).unwrap();
    fs::write(agent.join("AGENTS.md"), "Be helpful").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='loop'\nmodel='test-model'\nidle_compaction=true\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    run(&["run", "--agent", "tester", "first question"]);
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.execute(
        "UPDATE tasks SET created_at=datetime('now','-16 minutes')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE turn_completion SET completed_at=unixepoch()-960",
        [],
    )
    .unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("daemon")
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let count: i64 = db
            .query_row("SELECT count(*) FROM compactions", [], |r| r.get(0))
            .unwrap();
        if count == 1 {
            break;
        }
        if std::time::Instant::now() >= deadline {
            daemon.kill().unwrap();
            daemon.wait().unwrap();
            panic!("idle daemon did not compact");
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    run(&["compact"]);
    run(&["run", "--agent", "tester", "next question"]);
    let requests = server.join().unwrap();
    assert!(requests[1].contains("first question"));
    assert!(requests[2].contains("short summary"));
    assert!(!requests[2].contains("first question"));
    let original: String = db
        .query_row(
            "SELECT prompt FROM turns WHERE prompt='first question'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(original, "first question");
    let before: i64 = db
        .query_row("SELECT input FROM ledger WHERE task_id=1", [], |r| r.get(0))
        .unwrap();
    let after: i64 = db
        .query_row(
            "SELECT input FROM ledger WHERE task_id=(SELECT max(id) FROM tasks)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((before, after), (40000, 10));
}

#[test]
fn slow_compaction_does_not_block_the_daemon_queue() {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        for i in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut b = Vec::new();
            let end = loop {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                b.extend_from_slice(&chunk[..n]);
                if let Some(i) = b.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let h = String::from_utf8_lossy(&b[..end]);
            let len: usize = h
                .lines()
                .find_map(|s| {
                    s.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            while b.len() < end + len {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                b.extend_from_slice(&chunk[..n]);
            }
            if i == 1 {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(8)).unwrap();
            }
            let body = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":40000,"completion_tokens":2}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        }
    });
    let root = tempdir().unwrap();
    let loop_agent = root.path().join("agents/tester");
    let fake_agent = root.path().join("agents/other");
    fs::create_dir_all(&loop_agent).unwrap();
    fs::create_dir_all(&fake_agent).unwrap();
    fs::write(root.path().join("falcon.toml"),format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/'\nmodel='test'\n")).unwrap();
    fs::write(loop_agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        loop_agent.join("agent.toml"),
        "worker='loop'\nmodel='test'\nidle_compaction=true\n",
    )
    .unwrap();
    fs::write(fake_agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        fake_agent.join("agent.toml"),
        "worker='fake'\nmodel='test'\nresponse_file='response.toml'\n",
    )
    .unwrap();
    fs::write(
        fake_agent.join("response.toml"),
        "response='done'\ninput=1\ncache_read=0\ncache_write=0\noutput=1\n",
    )
    .unwrap();
    let run = |a: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .args(a)
            .output()
            .unwrap()
    };
    assert!(run(&["run", "--agent", "tester", "hello"]).status.success());
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.execute(
        "UPDATE turn_completion SET completed_at=unixepoch()-960",
        [],
    )
    .unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("daemon")
        .spawn()
        .unwrap();
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        run(&["enqueue", "--agent", "other", "hello"])
            .status
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut complete = false;
    while Instant::now() < deadline {
        complete = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE agent='other' AND status='completed')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if complete {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    release_tx.send(()).unwrap();
    server.join().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(complete, "queue stalled behind compaction");
}

/// A provider double: records every request (headers, body) and answers with
/// `respond(body)`. It runs until the test process exits.
type Requests = std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>;
fn fake_provider(
    respond: impl Fn(&str) -> (u16, String) + Send + 'static,
) -> (std::net::SocketAddr, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests: Requests = Default::default();
    let seen = requests.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut buffer = Vec::new();
            let mut chunk = [0; 65536];
            let header_end = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
                if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let length: usize = headers
                .lines()
                .find_map(|s| {
                    s.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            }
            let body = String::from_utf8_lossy(&buffer[header_end..]).into_owned();
            let (status, answer) = respond(&body);
            seen.lock().unwrap().push((headers, body));
            let reason = if status == 200 { "OK" } else { "Error" };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                answer.len()
            );
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    (address, requests)
}

fn completion(content: &str, input: i64) -> String {
    format!(
        r#"{{"choices":[{{"message":{{"content":"{content}"}}}}],"usage":{{"prompt_tokens":{input},"completion_tokens":2}}}}"#
    )
}

fn summaries(requests: &Requests) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, body)| body.contains("Summarize this session"))
        .map(|(_, body)| body.clone())
        .collect()
}

fn write_agent(root: &std::path::Path, name: &str, agent_toml: &str, instructions: &str) {
    let dir = root.join("agents").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("AGENTS.md"), instructions).unwrap();
    fs::write(dir.join("agent.toml"), agent_toml).unwrap();
}

fn falcon(root: &std::path::Path, args: &[&str]) -> std::process::Output {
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

fn ok(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A `claude` double: records its arguments and environment, reports 40,000 input tokens.
#[cfg(all(unix, feature = "worker-claude"))]
fn fake_claude(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let fake = root.join("claude");
    fs::write(&fake, r##"#!/bin/sh
printf '%s\n' "$@" >> arguments.txt
printf '%s\n' '--end--' >> arguments.txt
env > environment.txt
cat > /dev/null
printf '%s\n' '{"type":"result","is_error":false,"result":"claude-says-hi","usage":{"input_tokens":40000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":5}}'
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn only_loop_agents_with_idle_compaction_enabled_are_compacted() {
    let (address, requests) = fake_provider(|_| (200, completion("SUMMARY-XYZ", 40000)));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\n")).unwrap();
    fake_claude(root);
    write_agent(root, "c", "worker='claude'\nmodel='m'\n", "Reply briefly.");
    write_agent(root, "plain", "worker='loop'\nmodel='cheap'\n", "Plain.");
    write_agent(
        root,
        "opted",
        "worker='loop'\nmodel='cheap'\nidle_compaction=true\n",
        "Opted.",
    );
    write_agent(
        root,
        "bad",
        "worker='claude'\nmodel='m'\nidle_compaction=true\n",
        "Bad.",
    );
    ok(falcon(root, &["run", "--agent", "c", "claude one"]));
    ok(falcon(root, &["run", "--agent", "plain", "plain one"]));
    ok(falcon(root, &["run", "--agent", "opted", "opted one"]));
    let db = Connection::open(root.join("falcon.db")).unwrap();
    db.execute(
        "UPDATE turn_completion SET completed_at=unixepoch()-960",
        [],
    )
    .unwrap();
    ok(falcon(root, &["compact"]));
    let sent = summaries(&requests);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("opted one"));
    assert!(
        !sent
            .iter()
            .any(|s| s.contains("claude one") || s.contains("plain one"))
    );
    let compacted: Vec<String> = db
        .prepare("SELECT agent FROM compactions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(compacted, ["opted"]);
    // The daemon pass, started immediately, must not reach the other agents either.
    let stderr = root.join("daemon.err");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .arg("daemon")
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    thread::sleep(std::time::Duration::from_millis(1500));
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(summaries(&requests).len(), 1);
    let warning = fs::read_to_string(&stderr).unwrap();
    assert!(
        warning.contains("idle compaction enabled for agent opted"),
        "{warning}"
    );
    assert!(!warning.contains("idle compaction enabled for agent plain"));
    assert!(!warning.contains("idle compaction enabled for agent c "));
    let status = ok(falcon(root, &["status"]));
    assert!(
        status.contains("agent opted idle compaction on"),
        "{status}"
    );
    assert!(!status.contains("agent plain idle compaction"));
    assert!(
        status.contains("agent bad invalid: idle_compaction requires a loop worker"),
        "{status}"
    );
}

#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn loop_history_reaches_only_the_loop_worker_after_a_stable_prefix() {
    let (address, requests) = fake_provider(|_| (200, completion("loop-says-hi", 10)));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\n")).unwrap();
    fake_claude(root);
    write_agent(root, "c", "worker='claude'\nmodel='m'\n", "Reply briefly.");
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    ok(falcon(root, &["run", "--agent", "c", "claude one"]));
    ok(falcon(root, &["run", "--agent", "c", "claude two"]));
    let args = fs::read_to_string(root.join("work/c/arguments.txt")).unwrap();
    let second = args.split("--end--\n").nth(1).unwrap();
    assert!(!second.contains("claude one"), "{second}");
    assert!(!second.contains("claude-says-hi"), "{second}");
    let lines: Vec<&str> = second.lines().collect();
    let at = lines.iter().position(|l| *l == "--system-prompt").unwrap();
    assert_eq!(lines[at + 1], "Reply briefly.");
    assert_eq!(lines[at + 2], "--strict-mcp-config");
    ok(falcon(root, &["run", "--agent", "l", "loop one"]));
    ok(falcon(root, &["run", "--agent", "l", "loop two"]));
    let bodies: Vec<serde_json::Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|(_, body)| serde_json::from_str(body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 2);
    let system = serde_json::json!({"role":"system","content":"Be helpful"});
    assert_eq!(bodies[0]["messages"][0], system);
    assert_eq!(bodies[1]["messages"][0], system);
    assert_eq!(bodies[0]["messages"].as_array().unwrap().len(), 2);
    let history = serde_json::to_string(&bodies[1]["messages"]).unwrap();
    assert!(history.contains("loop one") && history.contains("loop-says-hi"));
    assert!(!history.contains("claude one"));
    assert_eq!(
        bodies[1]["messages"].as_array().unwrap().last().unwrap(),
        &serde_json::json!({"role":"user","content":"loop two"})
    );
}

#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn loop_api_key_is_removed_from_command_line_worker_environment() {
    let (address, requests) = fake_provider(|_| (200, completion("ok", 10)));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\napi_key_env='FALCON_TEST_LOOP_KEY'\n")).unwrap();
    fake_claude(root);
    write_agent(root, "c", "worker='claude'\nmodel='m'\n", "Reply briefly.");
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    let run = |agent: &str| {
        ok(Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root)
            .env("FALCON_TEST_LOOP_KEY", "not-a-real-key-123")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .args(["run", "--agent", agent, "hello"])
            .output()
            .unwrap())
    };
    run("c");
    let environment = fs::read_to_string(root.join("work/c/environment.txt")).unwrap();
    assert!(environment.contains("PATH="));
    assert!(!environment.contains("FALCON_TEST_LOOP_KEY"));
    assert!(!environment.contains("not-a-real-key-123"));
    // The loop worker itself still authenticates with the captured key.
    run("l");
    let headers = requests.lock().unwrap()[0].0.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer not-a-real-key-123"));
}

#[test]
fn loop_history_drops_oldest_turns_above_history_max_tokens() {
    let (address, requests) = fake_provider(|_| (200, completion("ok", 10)));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\nhistory_max_tokens=30\n")).unwrap();
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    let long = format!("alpha {}", "a".repeat(120));
    ok(falcon(root, &["run", "--agent", "l", &long]));
    ok(falcon(root, &["run", "--agent", "l", "beta question"]));
    ok(falcon(root, &["run", "--agent", "l", "gamma"]));
    let third = requests.lock().unwrap()[2].1.clone();
    assert!(third.contains("beta question"), "{third}");
    assert!(!third.contains("alpha"), "{third}");
    // The dropped turn is still stored.
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM turns WHERE prompt LIKE 'alpha%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, 1);
}

#[test]
fn oversized_loop_response_is_rejected_and_not_stored() {
    let big = completion(&"x".repeat(5_000_000), 10);
    let (address, _requests) = fake_provider(move |_| (200, big.clone()));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\n")).unwrap();
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    let output = falcon(root, &["run", "--agent", "l", "hello"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("loop response exceeds"), "{stderr}");
    assert!(!stderr.contains("xxxx"));
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let largest: i64 = db
        .query_row(
            "SELECT coalesce(max(length(response)),0) FROM turns",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(largest < 1_048_576, "{largest}");
    let state: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "failed");
}

#[test]
fn failed_compaction_backs_off_and_other_agents_still_compact() {
    let (address, requests) = fake_provider(|body| {
        if body.contains("Summarize this session") && body.contains("alpha-question") {
            (500, "{}".into())
        } else {
            (200, completion("SUMMARY", 40000))
        }
    });
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\n")).unwrap();
    let agent = "worker='loop'\nmodel='cheap'\nidle_compaction=true\n";
    write_agent(root, "a", agent, "A");
    write_agent(root, "b", agent, "B");
    ok(falcon(root, &["run", "--agent", "a", "alpha-question"]));
    ok(falcon(root, &["run", "--agent", "b", "beta-question"]));
    let db = Connection::open(root.join("falcon.db")).unwrap();
    db.execute(
        "UPDATE turn_completion SET completed_at=unixepoch()-960",
        [],
    )
    .unwrap();
    let first = falcon(root, &["compact"]);
    assert!(!first.status.success());
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("agent a"), "{stderr}");
    assert_eq!(summaries(&requests).len(), 2);
    let compacted: Vec<String> = db
        .prepare("SELECT agent FROM compactions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(compacted, ["b"]);
    let (failures, waiting): (i64, bool) = db
        .query_row(
            "SELECT failures, retry_at > unixepoch() FROM compaction_backoff WHERE agent='a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((failures, waiting), (1, true));
    let _ = falcon(root, &["compact"]);
    assert_eq!(summaries(&requests).len(), 2, "retried during backoff");
}

/// M10-1: with a custom `api_key_env`, the default variable name must not stay
/// visible to the command-line workers either.
#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn default_loop_key_name_is_removed_even_with_a_custom_api_key_env() {
    let (address, requests) = fake_provider(|_| (200, completion("ok", 10)));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\napi_key_env='FALCON_TEST_LOOP_KEY'\n")).unwrap();
    fake_claude(root);
    write_agent(root, "c", "worker='claude'\nmodel='m'\n", "Reply briefly.");
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    let run = |agent: &str| {
        ok(Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root)
            .env("FALCON_TEST_LOOP_KEY", "not-a-real-key-123")
            .env("FALCON_LOOP_API_KEY", "not-a-real-key-456")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .args(["run", "--agent", agent, "hello"])
            .output()
            .unwrap())
    };
    run("c");
    let environment = fs::read_to_string(root.join("work/c/environment.txt")).unwrap();
    assert!(
        !environment.contains("FALCON_TEST_LOOP_KEY"),
        "{environment}"
    );
    assert!(
        !environment.contains("FALCON_LOOP_API_KEY"),
        "{environment}"
    );
    assert!(!environment.contains("not-a-real-key-456"), "{environment}");
    // The loop worker still authenticates with the key of its own variable.
    run("l");
    let headers = requests.lock().unwrap()[0].0.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer not-a-real-key-123"));
}

/// M10-4: a redirect from the provider is reported as a redirect, not as a
/// parsing failure on an empty body.
#[test]
fn loop_provider_redirect_is_reported_as_a_redirect() {
    let (address, _) = fake_provider(|_| (302, String::new()));
    let root = tempdir().unwrap();
    let root = root.path();
    fs::write(root.join("falcon.toml"), format!("database='falcon.db'\nagents_dir='agents'\n[loop_worker]\nendpoint='http://{address}/v1/chat/completions'\nmodel='cheap'\n")).unwrap();
    write_agent(root, "l", "worker='loop'\nmodel='cheap'\n", "Be helpful");
    let output = falcon(root, &["run", "--agent", "l", "hello"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("redirect"), "{stderr}");
    assert!(stderr.contains("302"), "{stderr}");
    assert!(!stderr.contains("EOF while parsing"), "{stderr}");
    let db = Connection::open(root.join("falcon.db")).unwrap();
    let state: String = db
        .query_row("SELECT status FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(state, "failed");
}
