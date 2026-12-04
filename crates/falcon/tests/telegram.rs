#![cfg(all(feature = "telegram", feature = "worker-fake"))]
//! Telegram integration tests against a local fake Bot API server.
//!
//! The token has the shape of a real one (`<digits>:<secret>`), because the colon
//! once broke URL building for live drafts while a colon-free fake token passed.

use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const TOKEN: &str = "123456789:AAHfakeFAKEfake_fake-FAKE0123456789ab";

/// One request seen by the fake server: method, path, JSON body, arrival time.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    body: Value,
    at: Instant,
}

/// What the fake answers: HTTP status and raw body.
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(value: Value) -> Self {
        Reply {
            status: 200,
            body: value.to_string(),
        }
    }
    fn status(status: u16, value: Value) -> Self {
        Reply {
            status,
            body: value.to_string(),
        }
    }
    fn html(status: u16) -> Self {
        Reply {
            status,
            body: "<html>bad gateway</html>".into(),
        }
    }
    /// A proxy page instead of JSON: transient, without teloxide's 10 s 5xx pause.
    fn garbage() -> Self {
        Reply::html(200)
    }
}

type Handler = dyn FnMut(&Call, &[Call]) -> Reply + Send;

struct FakeTelegram {
    address: String,
    calls: Arc<Mutex<Vec<Call>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeTelegram {
    /// Serves `updates` through getUpdates honoring `offset`, and answers other
    /// methods through `handler`, which returns `None` for the default reply.
    fn start(
        updates: Vec<Value>,
        mut handler: impl FnMut(&Call, &[Call]) -> Option<Reply> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::<Call>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_calls, thread_stop) = (calls.clone(), stop.clone());
        let mut handle: Box<Handler> = Box::new(move |call: &Call, seen: &[Call]| {
            if let Some(reply) = handler(call, seen) {
                return reply;
            }
            if call.method == "GetUpdates" {
                let offset = call.body["offset"].as_i64().unwrap_or(0);
                let pending: Vec<Value> = updates
                    .iter()
                    .filter(|u| u["update_id"].as_i64().unwrap() >= offset)
                    .cloned()
                    .collect();
                Reply::json(json!({"ok":true,"result":pending}))
            } else if call.method == "sendMessageDraft" {
                Reply::json(json!({"ok":true,"result":true}))
            } else {
                let id = 100 + seen.len() as i64;
                let chat = call.body["chat_id"].clone();
                Reply::json(
                    json!({"ok":true,"result":{"message_id":id,"date":1,"chat":{"id":chat,"type":"private","first_name":"ok"},"text":"ok"}}),
                )
            }
        });
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                };
                stream.set_nonblocking(false).unwrap();
                let Some((path, body)) = read_request(&mut stream) else {
                    continue;
                };
                let method = path.rsplit('/').next().unwrap_or_default().to_owned();
                let call = Call {
                    method,
                    path,
                    body,
                    at: Instant::now(),
                };
                let seen = thread_calls.lock().unwrap().clone();
                let reply = handle(&call, &seen);
                thread_calls.lock().unwrap().push(call);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body
                );
            }
        });
        FakeTelegram {
            address,
            calls,
            stop,
            thread: Some(thread),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method == "SendMessage")
            .collect()
    }
}

impl Drop for FakeTelegram {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_request(s: &mut TcpStream) -> Option<(String, Value)> {
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut data = Vec::new();
    let mut b = [0u8; 8192];
    loop {
        let n = s.read(&mut b).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&b[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).into_owned();
            let len = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if data.len() >= end + 4 + len {
                let path = head.lines().next()?.split(' ').nth(1)?.to_owned();
                let body =
                    serde_json::from_slice(&data[end + 4..end + 4 + len]).unwrap_or(Value::Null);
                return Some((path, body));
            }
        }
    }
}

fn private_update(id: i64, chat: i64, thread: Option<i64>, text: &str) -> Value {
    let mut message = json!({"message_id":id,"date":1,"chat":{"id":chat,"type":"private","first_name":"ok"},"from":{"id":42,"is_bot":false,"first_name":"ok"},"text":text});
    if let Some(thread) = thread {
        message["message_thread_id"] = json!(thread);
    }
    json!({"update_id":id,"message":message})
}

fn group_update(id: i64, user: i64, thread: i64, text: &str) -> Value {
    json!({"update_id":id,"message":{"message_id":id,"date":1,"chat":{"id":123,"type":"supergroup","is_forum":true},"from":{"id":user,"is_bot":false,"first_name":"x"},"message_thread_id":thread,"text":text}})
}

/// A Falcon root with fake-worker agents. Each `(agent, thread_id, response, delay_ms)`
/// gets its own route in chat 123; `thread_id = None` maps the whole private chat.
fn setup(root: &Path, agents: &[(&str, Option<i64>, &str, u64)], extra: &str) {
    let mut config = format!(
        "database='falcon.db'\nagents_dir='agents'\n{extra}\n[telegram]\nallowed_users=[42]\n"
    );
    for (name, thread, response, delay) in agents {
        let dir = root.join("agents").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("AGENTS.md"), "test").unwrap();
        fs::write(
            dir.join("agent.toml"),
            "worker='fake'\nmodel='fake'\nresponse_file='response.toml'\n",
        )
        .unwrap();
        fs::write(
            dir.join("response.toml"),
            format!(
                "response={}\ninput=1\ncache_read=0\ncache_write=0\noutput=1\ndelay_ms={delay}\n",
                toml_string(response)
            ),
        )
        .unwrap();
        config.push_str("[[telegram.topics]]\nchat_id=123\n");
        if let Some(thread) = thread {
            config.push_str(&format!("thread_id={thread}\n"));
        }
        config.push_str(&format!("agent='{name}'\n"));
    }
    fs::write(root.join("falcon.toml"), config).unwrap();
}

fn toml_string(text: &str) -> String {
    format!(
        "\"{}\"",
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    )
}

fn falcon(root: &Path, server: &FakeTelegram) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
    command
        .current_dir(root)
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("FALCON_TELEGRAM_TOKEN", TOKEN)
        .args(["telegram", "--once", "--test-api-url", &server.address]);
    command
}

fn run_once(root: &Path, server: &FakeTelegram) -> Output {
    falcon(root, server).output().unwrap()
}

fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn query_i64(root: &Path, sql: &str) -> i64 {
    let db = rusqlite::Connection::open(root.join("falcon.db")).unwrap();
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn text_of(call: &Call) -> String {
    call.body["text"].as_str().unwrap_or_default().to_owned()
}

#[test]
fn polling_ignores_unknown_users_and_routes_allowed_topic() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(
        vec![
            group_update(1, 99, 7, "ignore"),
            group_update(2, 42, 7, "hello"),
        ],
        |_, _| None,
    );
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(text_of(&sent[0]), "answer");
    assert_eq!(sent[0].body["message_thread_id"], json!(7));
    assert_eq!(query_i64(root.path(), "SELECT count(*) FROM tasks"), 1);
    assert_eq!(
        query_i64(root.path(), "SELECT offset FROM telegram_offset"),
        3
    );
}

/// G1: a 5,000-character answer is split under Telegram's 4,096 limit, and the
/// other topic still gets its own answer in the same run.
#[test]
fn long_answer_is_split_and_other_topic_still_answers() {
    let root = tempdir().unwrap();
    let long = format!("{}\n{}", "a".repeat(3000), "b".repeat(1999));
    assert_eq!(long.chars().count(), 5000);
    setup(
        root.path(),
        &[
            ("alfa", Some(7), &long, 0),
            ("beta", Some(8), "beta-answer", 0),
        ],
        "",
    );
    let server = FakeTelegram::start(
        vec![
            private_update(1, 123, Some(7), "long please"),
            private_update(2, 123, Some(8), "short please"),
        ],
        |call, _| {
            // Real Telegram rejects texts over 4,096 characters.
            (call.method == "SendMessage" && text_of(call).chars().count() > 4096).then(|| {
                Reply::status(
                    400,
                    json!({"ok":false,"error_code":400,"description":"Bad Request: message is too long"}),
                )
            })
        },
    );
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    let alfa: Vec<String> = sent
        .iter()
        .filter(|c| c.body["message_thread_id"] == json!(7))
        .map(text_of)
        .collect();
    assert!(alfa.len() >= 2, "{alfa:?}");
    assert!(alfa.iter().all(|t| t.chars().count() <= 4096));
    let joined: String = alfa.concat();
    assert_eq!(
        joined.chars().filter(|c| !c.is_whitespace()).count(),
        4999,
        "text lost while splitting"
    );
    assert!(
        sent.iter()
            .any(|c| c.body["message_thread_id"] == json!(8) && text_of(c) == "beta-answer"),
        "second topic got no answer: {sent:?}"
    );
    assert_eq!(
        query_i64(root.path(), "SELECT offset FROM telegram_offset"),
        3
    );
    assert_eq!(
        query_i64(root.path(), "SELECT count(*) FROM telegram_inbox"),
        0
    );
}

/// G1: an empty answer advances the offset, is reported, and does not loop on restart.
#[test]
fn empty_answer_advances_offset_reports_and_does_not_loop() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("alfa", Some(7), "", 0)], "");
    let server = FakeTelegram::start(vec![private_update(1, 123, Some(7), "hi")], |call, _| {
        (call.method == "SendMessage" && text_of(call).trim().is_empty()).then(|| {
            Reply::status(
                400,
                json!({"ok":false,"error_code":400,"description":"Bad Request: message text is empty"}),
            )
        })
    });
    let first = run_once(root.path(), &server);
    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("empty answer"), "{stderr}");
    assert_eq!(
        query_i64(root.path(), "SELECT offset FROM telegram_offset"),
        2
    );
    let sent_first = server.sent().len();
    assert_eq!(sent_first, 1, "the user is told the answer was empty");
    assert!(text_of(&server.sent()[0]).contains("empty"));
    assert_ok(&run_once(root.path(), &server));
    assert_eq!(server.sent().len(), sent_first, "restart resent");
    assert_eq!(query_i64(root.path(), "SELECT count(*) FROM tasks"), 1);
}

/// G1: a definitive 400 on delivery is reported, the offset advances and the next
/// topic still answers; a restart neither resends nor reruns the turn.
#[test]
fn definitive_rejection_is_reported_and_does_not_block_other_topics() {
    let root = tempdir().unwrap();
    setup(
        root.path(),
        &[
            ("alfa", Some(7), "rejected", 0),
            ("beta", Some(8), "beta-answer", 0),
        ],
        "",
    );
    let server = FakeTelegram::start(
        vec![
            private_update(1, 123, Some(7), "one"),
            private_update(2, 123, Some(8), "two"),
        ],
        |call, _| {
            (call.method == "SendMessage" && text_of(call) == "rejected").then(|| {
                Reply::status(
                    400,
                    json!({"ok":false,"error_code":400,"description":"Bad Request: chat not found"}),
                )
            })
        },
    );
    let first = run_once(root.path(), &server);
    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("rejected"), "{stderr}");
    assert!(!stderr.contains(TOKEN));
    assert!(server.sent().iter().any(|c| text_of(c) == "beta-answer"));
    assert_eq!(
        query_i64(root.path(), "SELECT offset FROM telegram_offset"),
        3
    );
    let before = server.sent().len();
    assert_ok(&run_once(root.path(), &server));
    assert_eq!(server.sent().len(), before);
    assert_eq!(query_i64(root.path(), "SELECT count(*) FROM tasks"), 2);
}

/// A transient delivery failure keeps the answer and retries it without rerunning
/// the worker, in the same run or the next one.
#[test]
fn transient_delivery_failure_retries_without_rerunning_turn() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let failures = Arc::new(Mutex::new(5));
    let left = failures.clone();
    let server = FakeTelegram::start(
        vec![private_update(2, 123, Some(7), "hello")],
        move |call, _| {
            let mut left = left.lock().unwrap();
            (call.method == "SendMessage" && *left > 0).then(|| {
                *left -= 1;
                Reply::garbage()
            })
        },
    );
    let first = run_once(root.path(), &server);
    assert_ok(&first);
    assert_eq!(
        query_i64(root.path(), "SELECT count(*) FROM telegram_inbox"),
        1,
        "answer kept for retry"
    );
    let second = run_once(root.path(), &server);
    assert_ok(&second);
    assert_eq!(*failures.lock().unwrap(), 0);
    assert!(server.sent().len() >= 6, "{:?}", server.sent());
    assert_eq!(text_of(server.sent().last().unwrap()), "answer");
    assert_eq!(query_i64(root.path(), "SELECT count(*) FROM tasks"), 1);
    assert_eq!(
        query_i64(root.path(), "SELECT count(*) FROM telegram_inbox"),
        0
    );
}

/// G3: 500, 429 and 409 from getUpdates are retried; the run still answers.
#[test]
fn get_updates_transient_errors_are_retried() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(vec![private_update(1, 123, Some(7), "hi")], |call, seen| {
        if call.method != "GetUpdates" {
            return None;
        }
        match seen.iter().filter(|c| c.method == "GetUpdates").count() {
            0 => Some(Reply::html(500)),
            1 => Some(Reply::status(
                429,
                json!({"ok":false,"error_code":429,"description":"Too Many Requests: retry after 1","parameters":{"retry_after":1}}),
            )),
            2 => Some(Reply::status(
                409,
                json!({"ok":false,"error_code":409,"description":"Conflict: terminated by other getUpdates request; make sure that only one bot instance is running"}),
            )),
            _ => None,
        }
    });
    let output = run_once(root.path(), &server);
    assert_ok(&output);
    assert!(server.sent().iter().any(|c| text_of(c) == "answer"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
}

/// G3: 401 is definitive: exit with an error, without retrying.
#[test]
fn get_updates_unauthorized_exits() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(vec![], |_, _| {
        Some(Reply::status(
            401,
            json!({"ok":false,"error_code":401,"description":"Unauthorized"}),
        ))
    });
    let output = run_once(root.path(), &server);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid bot token"), "{stderr}");
    assert!(!stderr.contains(TOKEN));
    assert_eq!(server.calls().len(), 1);
}

/// G4: a slow turn in one topic does not delay another topic.
#[test]
fn turns_of_different_topics_run_in_parallel() {
    let root = tempdir().unwrap();
    setup(
        root.path(),
        &[
            ("alfa", Some(7), "slow", 3000),
            ("beta", Some(8), "fast", 0),
        ],
        "",
    );
    let server = FakeTelegram::start(
        vec![
            private_update(1, 123, Some(7), "one"),
            private_update(2, 123, Some(8), "two"),
        ],
        |_, _| None,
    );
    let started = Instant::now();
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    let fast = sent.iter().find(|c| text_of(c) == "fast").unwrap();
    let slow = sent.iter().find(|c| text_of(c) == "slow").unwrap();
    assert!(fast.at < slow.at, "beta waited for alfa");
    assert!(
        fast.at.duration_since(started) < Duration::from_millis(2500),
        "beta answered after {:?}",
        fast.at.duration_since(started)
    );
}

/// G4: `max_parallel_turns` caps concurrent turns.
#[test]
fn parallel_turns_are_capped() {
    let root = tempdir().unwrap();
    setup(
        root.path(),
        &[
            ("alfa", Some(7), "one", 1500),
            ("beta", Some(8), "two", 1500),
        ],
        "",
    );
    let config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        config.replace("[telegram]\n", "[telegram]\nmax_parallel_turns=1\n"),
    )
    .unwrap();
    let server = FakeTelegram::start(
        vec![
            private_update(1, 123, Some(7), "one"),
            private_update(2, 123, Some(8), "two"),
        ],
        |_, _| None,
    );
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    assert_eq!(sent.len(), 2);
    let gap = sent[1].at.duration_since(sent[0].at);
    assert!(gap >= Duration::from_millis(1200), "ran together: {gap:?}");
}

/// G5: worker errors and CLI stderr stay in the local log; chat gets a short notice.
#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn internal_errors_stay_out_of_chat() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "unused", 0)], "");
    fs::write(
        root.path().join("agents/tester/agent.toml"),
        "worker='claude'\nmodel='fake'\n",
    )
    .unwrap();
    write_claude(
        root.path(),
        "#!/bin/sh\ncat >/dev/null\necho 'STDERR-TAIL-DETAIL /home/someone/secret-path' >&2\nexit 3\n",
    );
    let server = FakeTelegram::start(vec![private_update(1, 123, Some(7), "hi")], |_, _| None);
    let output = run_once(root.path(), &server);
    assert_ok(&output);
    let sent = server.sent();
    assert_eq!(sent.len(), 1);
    let text = text_of(&sent[0]);
    assert!(!text.contains("STDERR-TAIL"), "{text}");
    assert!(!text.contains("exit"), "{text}");
    assert!(text.contains("could not answer"), "{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("tester"), "{stderr}");
}

/// G6: topic agents are validated at startup, before any Telegram request.
#[test]
fn topic_agents_are_validated_at_startup() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(vec![], |_, _| None);
    fs::remove_dir_all(root.path().join("agents/tester")).unwrap();
    let missing = run_once(root.path(), &server);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("tester"));

    setup(root.path(), &[("tester", Some(7), "answer", 0)], "mcp=true");
    let mcp = run_once(root.path(), &server);
    assert!(!mcp.status.success());
    assert!(String::from_utf8_lossy(&mcp.stderr).contains("mcp"));

    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    fs::remove_file(root.path().join("agents/tester/AGENTS.md")).unwrap();
    let no_instructions = run_once(root.path(), &server);
    assert!(!no_instructions.status.success());
    assert!(server.calls().is_empty(), "{:?}", server.calls());
}

/// G7: SIGTERM during a turn marks the task failed; the next run tells the user
/// the turn was interrupted instead of rerunning it.
#[cfg(unix)]
#[test]
fn sigterm_mid_turn_does_not_leave_task_running() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "late", 30_000)], "");
    let server = FakeTelegram::start(vec![private_update(1, 123, Some(7), "hi")], |_, _| None);
    let mut child = falcon(root.path(), &server).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let started = rusqlite::Connection::open(root.path().join("falcon.db"))
            .and_then(|db| {
                db.query_row(
                    "SELECT count(*) FROM telegram_inbox WHERE task_id IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )
            })
            .unwrap_or(0);
        if started == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "turn never started");
        thread::sleep(Duration::from_millis(50));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let stopped = Instant::now();
    let status = child.wait().unwrap();
    assert!(!status.success());
    assert!(stopped.elapsed() < Duration::from_secs(5));
    assert_eq!(
        query_i64(
            root.path(),
            "SELECT count(*) FROM tasks WHERE status='running'"
        ),
        0
    );
    assert_ok(&run_once(root.path(), &server));
    assert!(
        server
            .sent()
            .iter()
            .any(|c| text_of(c).contains("interrupted")),
        "{:?}",
        server.sent()
    );
    assert_eq!(query_i64(root.path(), "SELECT count(*) FROM tasks"), 1);
}

/// G8: the test endpoint needs the explicit flag; the environment variable alone
/// does not redirect requests (and the token) to it.
#[test]
fn test_url_environment_variable_is_ignored() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(vec![private_update(1, 123, Some(7), "hi")], |_, _| None);
    // A proxy port with nothing listening keeps the real API out of reach.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = format!("http://{}", proxy.local_addr().unwrap());
    drop(proxy);
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .env("FALCON_TELEGRAM_TOKEN", TOKEN)
        .env("FALCON_TELEGRAM_TEST_URL", &server.address)
        .env("HTTPS_PROXY", &proxy_address)
        .env("https_proxy", &proxy_address)
        .env("TELOXIDE_PROXY", &proxy_address)
        .env("ALL_PROXY", &proxy_address)
        .env("all_proxy", &proxy_address)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .args(["telegram", "--once"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(server.calls().is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(TOKEN));

    // Non-loopback endpoints are refused even with the flag.
    let remote = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .env("FALCON_TELEGRAM_TOKEN", TOKEN)
        .args(["telegram", "--once", "--test-api-url", "http://example.com"])
        .output()
        .unwrap();
    assert!(!remote.status.success());
    assert!(String::from_utf8_lossy(&remote.stderr).contains("loopback"));
}

/// G9: a private chat without topics maps through a route with only `chat_id`.
#[test]
fn private_chat_without_topic_is_routed() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "answer", 0)], "");
    let server = FakeTelegram::start(vec![private_update(1, 123, None, "hi")], |_, _| None);
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(text_of(&sent[0]), "answer");
    assert!(sent[0].body.get("message_thread_id").is_none());
}

#[cfg(unix)]
fn write_claude(root: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let fake = root.join("claude");
    fs::write(&fake, body).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(feature = "worker-claude")]
const CLAUDE_STREAM: &str = r##"#!/bin/sh
cat >/dev/null
if [ -n "$FALCON_TELEGRAM_TOKEN" ]; then exit 13; fi
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}}'
sleep 1
printf '%s\n' '{"type":"result","is_error":false,"result":"Hello world","usage":{"input_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":1}}'
"##;

/// G2: with a real-shaped token, private-chat drafts reach the server, with and
/// without a topic.
#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn claude_partial_output_is_sent_as_draft_before_final_response() {
    for thread in [Some(7), None] {
        let root = tempdir().unwrap();
        setup(root.path(), &[("tester", thread, "unused", 0)], "");
        fs::write(
            root.path().join("agents/tester/agent.toml"),
            "worker='claude'\nmodel='fake'\n",
        )
        .unwrap();
        write_claude(root.path(), CLAUDE_STREAM);
        let server =
            FakeTelegram::start(vec![private_update(2, 123, thread, "hello")], |_, _| None);
        let output = run_once(root.path(), &server);
        assert_ok(&output);
        let calls = server.calls();
        let draft = calls
            .iter()
            .find(|c| c.method == "sendMessageDraft")
            .unwrap_or_else(|| panic!("no live draft: {calls:?}"));
        assert_eq!(draft.path, format!("/bot{TOKEN}/sendMessageDraft"));
        assert_eq!(text_of(draft), "Hello");
        assert_eq!(
            draft.body.get("message_thread_id").cloned(),
            thread.map(|t| json!(t))
        );
        assert!(server.sent().iter().any(|c| text_of(c) == "Hello world"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("draft unavailable"));
    }
}

#[cfg(all(unix, feature = "worker-codex"))]
#[test]
fn codex_partial_output_is_sent_as_draft_before_final_response() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "unused", 0)], "");
    fs::write(
        root.path().join("agents/tester/agent.toml"),
        "worker='codex'\nmodel='fake'\n",
    )
    .unwrap();
    // The Codex worker runs only under Bubblewrap: on macOS `auto` picks
    // Seatbelt, which refuses it, so the test turns the sandbox off there, as
    // a macOS user must.
    if cfg!(target_os = "macos") {
        let config = root.path().join("falcon.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{text}\n[sandbox]\nmode = 'off'\n")).unwrap();
    }
    let fake = root.path().join("codex");
    fs::write(&fake, r##"#!/usr/bin/env python3
import json,sys,time
def read(): return json.loads(sys.stdin.readline())
def send(x): print(json.dumps(x),flush=True)
m=read(); send({'id':m['id'],'result':{}})
read()
m=read(); send({'id':m['id'],'result':{'thread':{'id':'thread1'},'model':'fake'}})
m=read(); send({'id':m['id'],'result':{'turn':{'id':'turn1'}}})
send({'method':'item/agentMessage/delta','params':{'threadId':'thread1','turnId':'turn1','delta':'Hello'}})
time.sleep(1)
send({'method':'item/completed','params':{'threadId':'thread1','turnId':'turn1','item':{'type':'agentMessage','text':'Hello world','phase':'final_answer'}}})
send({'method':'thread/tokenUsage/updated','params':{'threadId':'thread1','turnId':'turn1','tokenUsage':{'total':{'inputTokens':1,'cachedInputTokens':0,'outputTokens':1}}}})
send({'method':'turn/completed','params':{'threadId':'thread1','turn':{'id':'turn1','status':'completed'}}})
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let server = FakeTelegram::start(vec![private_update(2, 123, Some(7), "hello")], |_, _| None);
    assert_ok(&run_once(root.path(), &server));
    let calls = server.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.method == "sendMessageDraft" && text_of(c) == "Hello"),
        "no live draft with text: {calls:?}"
    );
    assert!(server.sent().iter().any(|c| text_of(c) == "Hello world"));
}

#[cfg(all(unix, feature = "worker-claude"))]
#[test]
fn group_preview_uses_message_and_edit_not_private_chat_draft() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "unused", 0)], "");
    fs::write(
        root.path().join("agents/tester/agent.toml"),
        "worker='claude'\nmodel='fake'\n",
    )
    .unwrap();
    write_claude(root.path(), CLAUDE_STREAM);
    let server = FakeTelegram::start(vec![group_update(2, 42, 7, "hello")], |call, _| {
        (call.method == "sendMessageDraft").then(|| {
            Reply::status(
                400,
                json!({"ok":false,"error_code":400,"description":"private chats only"}),
            )
        })
    });
    assert_ok(&run_once(root.path(), &server));
    let calls = server.calls();
    assert!(
        !calls.iter().any(|c| c.method == "sendMessageDraft"),
        "private draft used in group"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.method == "SendMessage" && text_of(c) == "Hello"),
        "missing preview: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.method == "EditMessageText" && text_of(c) == "Hello world"),
        "missing final edit: {calls:?}"
    );
}

/// M16-1: a key in the wrong table stops the start instead of being ignored.
#[test]
fn unknown_telegram_keys_stop_the_start() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", Some(7), "answer", 0)], "");
    let server = FakeTelegram::start(vec![], |_, _| None);
    let mut config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    let write = |config: &str| fs::write(root.path().join("falcon.toml"), config).unwrap();

    // `max_parallel_turns` belongs to [telegram], not to a topic.
    let wrong_table = config.replace(
        "[[telegram.topics]]\nchat_id=123\n",
        "[[telegram.topics]]\nchat_id=123\nmax_parallel_turns=1\n",
    );
    assert_ne!(wrong_table, config);
    write(&wrong_table);
    let wrong = run_once(root.path(), &server);
    assert!(!wrong.status.success());
    let stderr = String::from_utf8_lossy(&wrong.stderr);
    assert!(stderr.contains("max_parallel_turns"), "{stderr}");
    assert!(server.calls().is_empty(), "{:?}", server.calls());

    // A key nobody knows, in [telegram].
    config = config.replace("[telegram]\n", "[telegram]\nmax_parallel_turn=2\n");
    write(&config);
    let unknown = run_once(root.path(), &server);
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("max_parallel_turn"), "{stderr}");
    assert!(server.calls().is_empty(), "{:?}", server.calls());

    // The right place still starts.
    config = config.replace(
        "[telegram]\nmax_parallel_turn=2\n",
        "[telegram]\nmax_parallel_turns=1\n",
    );
    write(&config);
    assert_ok(&run_once(root.path(), &server));
}

// Ticket 17: approvals with buttons, alerts and the daily report.

/// A fake that also answers answerCallbackQuery like Telegram (`true`).
fn fake(updates: Vec<Value>) -> FakeTelegram {
    FakeTelegram::start(updates, |call, _| {
        (call.method == "AnswerCallbackQuery")
            .then(|| Reply::json(json!({"ok":true,"result":true})))
    })
}

fn sql(root: &Path, statement: &str) {
    let db = rusqlite::Connection::open(root.join("falcon.db")).unwrap();
    db.execute_batch(statement).unwrap();
}

fn query_text(root: &Path, statement: &str) -> String {
    let db = rusqlite::Connection::open(root.join("falcon.db")).unwrap();
    db.query_row(statement, [], |r| r.get(0)).unwrap()
}

/// Runs a falcon command in the root and returns its output.
fn falcon_cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

/// Queues an `ask_user` approval for `tester`, as the tool would.
fn ask(root: &Path, question: &str) {
    assert_ok(&falcon_cli(root, &["approvals"]));
    let db = rusqlite::Connection::open(root.join("falcon.db")).unwrap();
    db.execute(
        "INSERT INTO approvals(agent, kind, question) VALUES ('tester', 'ask_user', ?1)",
        [question],
    )
    .unwrap();
}

fn press(id: i64, user: i64, chat: i64, message: i64, data: &str) -> Value {
    json!({"update_id":id,"callback_query":{
        "id":format!("press-{id}"),
        "from":{"id":user,"is_bot":false,"first_name":"x","username":"phone"},
        "message":{"message_id":message,"date":1,"chat":{"id":chat,"type":"private","first_name":"x"},"text":"Approval"},
        "chat_instance":"x","data":data}})
}

/// The callback data of the button `label` on the message that asked approval `id`.
fn button(server: &FakeTelegram, id: i64, label: &str) -> String {
    let asked = server
        .sent()
        .into_iter()
        .find(|c| text_of(c).starts_with(&format!("Approval {id} ")))
        .expect("approval message");
    asked.body["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["text"] == label)
        .unwrap()["callback_data"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn message_of(root: &Path, id: i64) -> i64 {
    query_i64(
        root,
        &format!("SELECT message_id FROM telegram_approvals WHERE approval_id={id}"),
    )
}

fn answers(server: &FakeTelegram) -> Vec<String> {
    server
        .calls()
        .into_iter()
        .filter(|c| c.method == "AnswerCallbackQuery")
        .map(|c| c.body["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn edits(server: &FakeTelegram) -> Vec<String> {
    server
        .calls()
        .into_iter()
        .filter(|c| c.method == "EditMessageText")
        .map(|c| text_of(&c))
        .collect()
}

fn wake_tasks(root: &Path) -> i64 {
    query_i64(
        root,
        "SELECT count(*) FROM tasks WHERE prompt LIKE 'Approval %'",
    )
}

/// Ticket 17, criterion 1: the approval reaches the phone with Yes/No buttons;
/// Yes from an allowed user decides it once, recorded with who, how and when,
/// and wakes the agent once; later presses only show the outcome.
#[test]
fn approval_from_phone_unlocks_the_action() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    ask(root.path(), "Publish the site?\u{202E}gnihton");

    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    let asked = first.sent();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].body["chat_id"], json!(123));
    assert_eq!(
        text_of(&asked[0]),
        "Approval 1 (ask_user) from tester:\n\nPublish the site? gnihton"
    );
    let yes = button(&first, 1, "Yes");
    let no = button(&first, 1, "No");
    assert!(
        yes.starts_with("a:1:y:") && no.starts_with("a:1:n:"),
        "{yes} {no}"
    );
    assert!(yes.len() <= 64, "Telegram limits callback data to 64 bytes");
    let message = message_of(root.path(), 1);

    let second = fake(vec![press(10, 42, 123, message, &yes)]);
    assert_ok(&run_once(root.path(), &second));
    assert_eq!(answers(&second), vec!["Approval 1 approved."]);
    let edited = edits(&second);
    assert_eq!(edited.len(), 1, "{edited:?}");
    assert!(
        edited[0].contains("approved by telegram:42 (@phone) via telegram at 20"),
        "{edited:?}"
    );
    assert_eq!(
        query_text(
            root.path(),
            "SELECT status || '|' || decided_by || '|' || decided_via FROM approvals WHERE id=1"
        ),
        "approved|telegram:42 (@phone)|telegram"
    );
    assert_eq!(wake_tasks(root.path()), 1);
    assert!(
        query_text(
            root.path(),
            "SELECT prompt FROM tasks WHERE prompt LIKE 'Approval 1%'"
        )
        .contains("the user answered yes (telegram:42 (@phone) via telegram"),
    );

    // Yes again and No: nothing changes, the user sees the outcome.
    let third = fake(vec![
        press(11, 42, 123, message, &yes),
        press(12, 42, 123, message, &no),
    ]);
    assert_ok(&run_once(root.path(), &third));
    let replies = answers(&third);
    assert_eq!(replies.len(), 2, "{replies:?}");
    for reply in &replies {
        assert!(
            reply.starts_with("Already decided: approved by telegram:42"),
            "{reply}"
        );
    }
    assert_eq!(wake_tasks(root.path()), 1, "one wake-up only");
    assert_eq!(
        query_text(root.path(), "SELECT status FROM approvals WHERE id=1"),
        "approved"
    );
    assert!(third.sent().is_empty(), "the approval is not sent again");
}

/// Decided at the terminal first: the Telegram message shows the outcome and
/// drops its buttons; a later press changes nothing and wakes nobody.
#[test]
fn approval_decided_at_the_terminal_is_shown_and_not_redone() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    ask(root.path(), "Delete the draft?");
    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    let yes = button(&first, 1, "Yes");
    let message = message_of(root.path(), 1);
    assert_ok(&falcon_cli(root.path(), &["deny", "1"]));

    let second = fake(vec![]);
    assert_ok(&run_once(root.path(), &second));
    let edited = edits(&second);
    assert_eq!(edited.len(), 1, "{edited:?}");
    assert!(edited[0].contains("denied by "), "{edited:?}");
    assert!(edited[0].contains("via terminal"), "{edited:?}");
    let call = second
        .calls()
        .into_iter()
        .find(|c| c.method == "EditMessageText")
        .unwrap();
    assert!(call.body.get("reply_markup").is_none(), "no buttons left");

    let third = fake(vec![press(10, 42, 123, message, &yes)]);
    assert_ok(&run_once(root.path(), &third));
    let replies = answers(&third);
    assert!(
        replies[0].starts_with("Already decided: denied by "),
        "{replies:?}"
    );
    assert_eq!(wake_tasks(root.path()), 1, "only the terminal's wake-up");
    assert_eq!(
        query_text(root.path(), "SELECT decided_via FROM approvals WHERE id=1"),
        "terminal"
    );
}

/// Presses from users outside the allowlist, with data copied to another
/// approval or chat, on another message, or made up, decide nothing.
#[test]
fn forged_or_foreign_presses_decide_nothing() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    ask(root.path(), "First?");
    ask(root.path(), "Second?");
    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    assert_eq!(first.sent().len(), 2);
    let yes = button(&first, 1, "Yes");
    let signature = yes.rsplit(':').next().unwrap();
    let message = message_of(root.path(), 1);
    let other_message = message_of(root.path(), 2);

    let second = fake(vec![
        press(10, 99, 123, message, &yes),
        press(11, 42, 123, other_message, &format!("a:2:y:{signature}")),
        press(12, 42, 999, message, &yes),
        press(13, 42, 123, other_message, &yes),
        press(14, 42, 123, message, "a:1:y:0000000000000000"),
        press(15, 42, 123, message, "approve everything"),
    ]);
    assert_ok(&run_once(root.path(), &second));

    let replies = answers(&second);
    assert_eq!(replies.len(), 6, "{replies:?}");
    assert_eq!(replies[0], "You are not allowed to answer.");
    for reply in &replies[1..] {
        assert_eq!(reply, "This button is not valid.");
    }
    assert_eq!(
        query_i64(
            root.path(),
            "SELECT count(*) FROM approvals WHERE status='pending'"
        ),
        2
    );
    assert_eq!(wake_tasks(root.path()), 0);
    assert!(edits(&second).is_empty());
}

/// Alerts: a failed task, a worker out of quota and an agent spending far
/// more than its 7-day average each reach the notify chat once. History from
/// before the first start and Telegram's own turns (already answered in their
/// chat) give no alert.
#[test]
fn alerts_for_failure_quota_and_spending_are_sent_once() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    assert_ok(&falcon_cli(root.path(), &["approvals"]));
    sql(
        root.path(),
        "INSERT INTO tasks(id, agent, prompt, status) VALUES (1, 'tester', 'old', 'failed');",
    );
    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    assert!(first.sent().is_empty(), "{:?}", first.sent());

    sql(
        root.path(),
        "INSERT INTO tasks(id, agent, prompt, status) VALUES (2, 'tester', 'job', 'failed');
         INSERT INTO tasks(id, agent, prompt, status) VALUES (3, 'tester', 'chat', 'failed');
         INSERT INTO telegram_tasks(task_id) VALUES (3);
         INSERT INTO tasks(id, agent, prompt, status) VALUES (4, 'tester', 'big', 'completed');
         INSERT INTO turns(id, task_id, prompt, response, worker, model, quota_exhausted)
           VALUES (1, 4, 'big', '', 'claude', 'opus', 1);
         INSERT INTO ledger(task_id, turn_id, agent, worker, model, input, cache_read, cache_write, output, ts)
           VALUES (4, 1, 'tester', 'claude', 'opus', 6000, 0, 0, 1000, strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day')),
                  (4, 1, 'tester', 'claude', 'opus', 250000, 900000, 40000, 10000, strftime('%Y-%m-%dT%H:%M:%fZ','now'));",
    );
    let second = fake(vec![]);
    assert_ok(&run_once(root.path(), &second));
    let texts: Vec<String> = second.sent().iter().map(text_of).collect();
    assert_eq!(texts.len(), 3, "{texts:?}");
    assert!(
        texts[0].contains("task 2 of agent tester failed"),
        "{texts:?}"
    );
    assert!(
        texts[1].contains("agent tester: worker claude (opus) reached its quota in task 4"),
        "{texts:?}"
    );
    assert!(
        texts[2].contains("agent tester used 300000 tokens today") && texts[2].contains("(1000)"),
        "{texts:?}"
    );
    assert!(
        second
            .sent()
            .iter()
            .all(|c| c.body["chat_id"] == json!(123))
    );

    let third = fake(vec![]);
    assert_ok(&run_once(root.path(), &third));
    assert!(
        third.sent().is_empty(),
        "each alert once: {:?}",
        third.sent()
    );
}

/// Ticket 17, criterion 2: a routine with `report = "tokens"` queues the
/// token summary of the last 24 hours, and `falcon telegram` sends it.
#[test]
fn daily_report_is_sent_by_a_routine() {
    let root = tempdir().unwrap();
    setup(
        root.path(),
        &[("tester", None, "ok", 0)],
        "[[routines]]\nname='daily'\nreport='tokens'\nevery_seconds=3600\n",
    );
    assert_ok(&falcon_cli(
        root.path(),
        &["run", "--agent", "tester", "hi"],
    ));
    // The report covers the 24 hours before its scheduled time: move the turn
    // safely inside that window.
    sql(
        root.path(),
        "UPDATE ledger SET ts = strftime('%Y-%m-%dT%H:%M:%fZ','now','-2 hours');",
    );
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .arg("daemon")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let db = rusqlite::Connection::open(root.path().join("falcon.db")).unwrap();
        let queued: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='notifications'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if queued == 1
            && db
                .query_row("SELECT count(*) FROM notifications", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
                == 1
        {
            break;
        }
        assert!(Instant::now() < deadline, "the routine queued no report");
        thread::sleep(Duration::from_millis(50));
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert_eq!(
        query_i64(root.path(), "SELECT count(*) FROM tasks"),
        1,
        "a report routine queues no task"
    );

    let server = fake(vec![]);
    assert_ok(&run_once(root.path(), &server));
    let sent = server.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let text = text_of(&sent[0]);
    assert!(text.starts_with("Falcon tokens, 24 hours to "), "{text}");
    assert!(
        text.contains("tester: 1 turns, input 1, output 1, cache read 0, cache write 0"),
        "{text}"
    );
    let again = fake(vec![]);
    assert_ok(&run_once(root.path(), &again));
    assert!(again.sent().is_empty(), "sent once");
}

/// A report routine has no agent or prompt and no webhook.
#[test]
fn report_routine_with_agent_or_webhook_is_refused() {
    for (extra, expected) in [
        (
            "[[routines]]\nname='r'\nreport='tokens'\nagent='tester'\nprompt='x'\nevery_seconds=60\n",
            "has no agent or prompt",
        ),
        (
            "[[routines]]\nname='r'\nreport='tokens'\nwebhook_token_env='X'\n",
            "not from a webhook",
        ),
        (
            "[[routines]]\nname='r'\nreport='money'\nevery_seconds=60\n",
            "report must be \"tokens\"",
        ),
    ] {
        let root = tempdir().unwrap();
        setup(root.path(), &[("tester", None, "ok", 0)], extra);
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root.path())
            .arg("daemon")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = daemon.kill();
                panic!("daemon accepted {extra}");
            }
            thread::sleep(Duration::from_millis(30));
        }
        let output = daemon.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(expected),
            "{stderr}"
        );
    }
}

/// The notify chat must be one of the configured chats.
#[test]
fn notify_chat_outside_the_topics_is_refused() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    let config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        config.replace(
            "allowed_users=[42]\n",
            "allowed_users=[42]\nnotify={chat_id=777}\n",
        ),
    )
    .unwrap();
    let server = fake(vec![]);
    let output = run_once(root.path(), &server);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("notify chat_id"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// M17-1. A question near or over Telegram's 4096-unit limit is cut in the
/// message, so both the request and the edit with the outcome fit.
#[test]
fn long_approval_question_is_cut_to_fit_with_the_outcome() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    ask(root.path(), &"é".repeat(4090));
    ask(root.path(), &"😀".repeat(3000));
    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    let sent = first.sent();
    assert_eq!(sent.len(), 2);
    for call in &sent {
        let text = text_of(call);
        assert!(text.encode_utf16().count() <= 4096, "{}", text.len());
        assert!(text.ends_with('…'), "cut is shown");
    }
    assert_ok(&falcon_cli(root.path(), &["deny", "1"]));
    assert_ok(&falcon_cli(root.path(), &["approve", "2"]));

    let second = fake(vec![]);
    assert_ok(&run_once(root.path(), &second));
    let edited = edits(&second);
    assert_eq!(edited.len(), 2, "{}", edited.len());
    for text in &edited {
        assert!(text.encode_utf16().count() <= 4096, "{}", text.len());
        assert!(
            text.contains("… \n\n") || text.contains("…\n\n"),
            "question cut before the outcome"
        );
        assert!(text.contains(" via terminal at "), "outcome kept");
    }
}

/// Spending alert default floor: 100000 tokens a day, as in docs/telegram.md
/// and ticket 17; 150000 tokens against a small average alerts.
#[test]
fn spending_alert_default_floor_is_100k_tokens() {
    let root = tempdir().unwrap();
    setup(root.path(), &[("tester", None, "ok", 0)], "");
    let first = fake(vec![]);
    assert_ok(&run_once(root.path(), &first));
    sql(
        root.path(),
        "INSERT INTO tasks(id, agent, prompt, status) VALUES (9, 'tester', 'job', 'completed');
         INSERT INTO turns(id, task_id, prompt, response, worker, model)
           VALUES (9, 9, 'job', '', 'claude', 'opus');
         INSERT INTO ledger(task_id, turn_id, agent, worker, model, input, cache_read, cache_write, output, ts)
           VALUES (9, 9, 'tester', 'claude', 'opus', 140000, 0, 0, 10000, strftime('%Y-%m-%dT%H:%M:%fZ','now'));",
    );
    let second = fake(vec![]);
    assert_ok(&run_once(root.path(), &second));
    let texts: Vec<String> = second.sent().iter().map(text_of).collect();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("agent tester used 150000 tokens today"),
        "{texts:?}"
    );
}
