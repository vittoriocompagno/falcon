#![cfg(all(unix, feature = "plane", feature = "mcp", feature = "worker-fake"))]

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Output, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

/// The Falcon MCP server of one agent session, spoken to over stdio.
struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
}

impl Session {
    fn start(root: &Path, agent: &str, task: Option<i64>) -> Session {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", agent]);
        if let Some(task) = task {
            command.args(["--task", &task.to_string()]);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut session = Session {
            child,
            stdin,
            lines,
            next_id: 0,
        };
        session.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
        );
        session
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let message = json!({"jsonrpc":"2.0","id":self.next_id,"method":method,"params":params});
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(10))
                .expect("no message from the MCP server");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == self.next_id {
                return reply;
            }
        }
    }

    /// Calls a tool and returns its text and whether it is a tool error.
    fn call(&mut self, tool: &str, arguments: Value) -> (String, bool) {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned();
        (text, reply["result"]["isError"] == true)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `falcon daemon` for a root, stopped when dropped.
struct Daemon(Child);

impl Daemon {
    fn start(root: &Path) -> Daemon {
        Daemon(
            Command::new(env!("CARGO_BIN_EXE_falcon"))
                .current_dir(root)
                .arg("daemon")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A Falcon root with `mcp = true`, channel `team` (lead `capo`, members
/// `spec` and `terzo`) plus `extra`, and fake agents `(name, response, delay_ms)`.
fn root(extra: &str, agents: &[(&str, &str, u64)]) -> TempDir {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\nmcp = true\n\n[channels.team]\nlead = 'capo'\nmembers = ['spec', 'terzo']\n{extra}"),
    )
    .unwrap();
    for (name, response, delay) in agents {
        let dir = root.path().join("agents").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("AGENTS.md"), format!("You are {name}.")).unwrap();
        fs::write(
            dir.join("agent.toml"),
            "worker = 'fake'\nmodel = 'fake'\nmcp = false\nresponse_file = 'response.toml'\n",
        )
        .unwrap();
        fs::write(
            dir.join("response.toml"),
            format!(
                "response = '{response}'\ninput = 10\ncache_read = 0\ncache_write = 0\noutput = 2\ndelay_ms = {delay}\n"
            ),
        )
        .unwrap();
    }
    root
}

fn db(root: &TempDir) -> Connection {
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

/// Polls `query` until it returns true, for at most 20 seconds.
fn wait_for(db: &Connection, what: &str, query: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !db
        .query_row(query, [], |r| r.get::<_, bool>(0))
        .optional()
        .unwrap()
        .unwrap_or(false)
    {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

const TEAM: &[(&str, &str, u64)] = &[
    ("capo", "lead answer", 0),
    ("spec", "spec answer", 0),
    ("terzo", "third answer", 0),
    ("fuori", "outsider", 0),
];

fn falcon(root: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(args)
        .output()
        .unwrap()
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn post(root: &TempDir, text: &str) -> String {
    ok(falcon(root, &["channel", "post", "team", text]))
}

fn rows(db: &Connection, query: &str) -> Vec<(String, String)> {
    db.prepare(query)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Only the addressed agent gets a turn: the lead when nobody is mentioned,
/// `@spec` otherwise; the answer is posted back to the channel.
#[test]
fn only_addressed_agents_get_a_turn_and_answers_are_posted() {
    let root = root("", TEAM);
    assert!(post(&root, "Ciao a tutti").contains("woken: capo"));
    assert!(post(&root, "@spec puoi controllare i log?").contains("woken: spec"));
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "both answers",
        "SELECT count(*) = 4 FROM channel_messages",
    );
    assert_eq!(
        rows(&db, "SELECT agent, status FROM tasks ORDER BY id"),
        [
            ("capo".to_owned(), "completed".to_owned()),
            ("spec".to_owned(), "completed".to_owned())
        ],
        "terzo and the outsider get nothing"
    );
    let authors: Vec<String> = rows(&db, "SELECT author, text FROM channel_messages ORDER BY id")
        .into_iter()
        .map(|(author, _)| author)
        .collect();
    assert_eq!(authors.len(), 4);
    assert!(authors.contains(&"capo".to_owned()) && authors.contains(&"spec".to_owned()));
    let log = ok(falcon(&root, &["channel", "log", "team"]));
    assert!(
        log.contains("spec: spec answer") && log.contains("user: @spec"),
        "{log}"
    );

    // Unknown channel and agents outside it are refused.
    assert!(
        !falcon(&root, &["channel", "post", "nope", "x"])
            .status
            .success()
    );
}

/// Criterion 1: the prompt of a channel turn holds a short summary, not the
/// history, so its size stays flat as the channel grows. Numbers by Falcon's
/// estimate of four bytes per token; `--nocapture` prints them.
#[test]
fn channel_turn_prompt_stays_small_as_history_grows() {
    let root = root("", TEAM);
    post(&root, "Inizio");
    let db = db(&root);
    let filler = "Aggiornamento sul lavoro: ho letto i log del server, ho controllato le metriche e preparato una nota con le cose da sistemare. ".repeat(3);
    let mut measured = Vec::new();
    let mut posted = 1;
    for target in [10, 50, 200] {
        while posted < target {
            db.execute(
                "INSERT INTO channel_messages(channel, author, text) VALUES ('team', ?1, ?2)",
                [
                    if posted % 2 == 0 { "capo" } else { "terzo" },
                    filler.as_str(),
                ],
            )
            .unwrap();
            posted += 1;
        }
        post(&root, "@spec riassumi lo stato per favore");
        let prompt: String = db
            .query_row(
                "SELECT prompt FROM tasks WHERE agent = 'spec' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let history: String = rows(
            &db,
            "SELECT author, text FROM channel_messages WHERE channel = 'team' ORDER BY id",
        )
        .into_iter()
        .map(|(author, text)| format!("{author}: {text}\n"))
        .collect();
        let with_history = prompt.len() + history.len();
        eprintln!(
            "channel tokens: {posted} earlier messages -> prompt {} tokens, with full history {} tokens",
            prompt.len().div_ceil(4),
            with_history.div_ceil(4)
        );
        assert!(prompt.contains("riassumi lo stato"), "{prompt}");
        assert!(
            prompt.contains(&format!("Summary: {posted} earlier messages")),
            "{prompt}"
        );
        assert!(prompt.contains("channel_history"), "{prompt}");
        measured.push((prompt.len(), with_history));
        posted += 1; // the user message just posted
    }
    let (small, big) = (measured[0].0, measured[2].0);
    assert!(
        small.div_ceil(4) < 400 && big.div_ceil(4) < 400,
        "{measured:?}"
    );
    assert!(
        big.abs_diff(small) < 200,
        "the prompt does not grow with the channel: {measured:?}"
    );
    assert!(
        measured[2].1 > 20 * big,
        "full history is far larger: {measured:?}"
    );
}

/// Criterion 2: the history is readable on request, only by members, within a
/// cap of messages and bytes, page by page.
#[test]
fn history_is_readable_on_request_with_a_cap() {
    let root = root("", TEAM);
    post(&root, "messaggio 1");
    let db = db(&root);
    for i in 2..=120 {
        db.execute(
            "INSERT INTO channel_messages(channel, author, text) VALUES ('team', 'capo', ?1)",
            [format!(
                "messaggio {i} {}",
                "x".repeat(if i == 120 { 9_000 } else { 50 })
            )],
        )
        .unwrap();
    }
    let mut spec = Session::start(root.path(), "spec", None);
    let (text, error) = spec.call("channel_history", json!({"channel": "team", "limit": 500}));
    assert!(!error, "{text}");
    assert!(text.len() < 8_200, "byte cap: {}", text.len());
    assert!(
        text.contains("[truncated]") && text.contains("before = 120"),
        "{text:.300}"
    );

    let (text, error) = spec.call(
        "channel_history",
        json!({"channel": "team", "before": 120, "limit": 500}),
    );
    assert!(!error, "{text}");
    let lines = text.lines().filter(|l| l.starts_with('#')).count();
    assert_eq!(lines, 50, "message cap");
    assert!(
        text.contains("#119 capo: messaggio 119") && text.contains("before = 70"),
        "{text:.200}"
    );

    let (text, error) = spec.call("channel_history", json!({"channel": "team", "before": 3}));
    assert!(
        !error && text.contains("#1 ") && text.contains("#2 ") && !text.contains("Older"),
        "{text}"
    );

    let (text, error) = Session::start(root.path(), "fuori", None)
        .call("channel_history", json!({"channel": "team"}));
    assert!(error && text.contains("not a member"), "{text}");
}

/// An agent addresses another member with `channel_post`; mentions an exchange
/// starts are capped per user message.
#[test]
fn agents_address_each_other_within_the_turn_cap() {
    let root = root("max_turns_per_message = 3\n", TEAM);
    post(&root, "@capo organizza");
    let db = db(&root);
    // The lead's turn (task 1) addresses spec and terzo: turns 2 and 3 of 3.
    let mut capo = Session::start(root.path(), "capo", Some(1));
    let (text, error) = capo.call(
        "channel_post",
        json!({"channel": "team", "text": "@spec @terzo dividetevi il lavoro"}),
    );
    assert!(!error && text.contains("woken: spec, terzo"), "{text}");
    let (text, error) = Session::start(root.path(), "spec", Some(2)).call(
        "channel_post",
        json!({"channel": "team", "text": "@terzo aiutami"}),
    );
    assert!(error && text.contains("max_turns_per_message"), "{text}");
    // Without mentions it is still fine, and wakes nobody.
    let (text, error) = Session::start(root.path(), "spec", Some(2))
        .call("channel_post", json!({"channel": "team", "text": "fatto"}));
    assert!(!error && !text.contains("woken"), "{text}");
    let (text, error) = Session::start(root.path(), "fuori", None).call(
        "channel_post",
        json!({"channel": "team", "text": "@capo ciao"}),
    );
    assert!(error && text.contains("not a member"), "{text}");
    let tasks: i64 = db
        .query_row("SELECT count(*) FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tasks, 3);
}

#[test]
fn bad_channel_config_is_refused() {
    for extra in ["max_turns_per_message = 0\n", "colour = 'red'\n"] {
        let root = root(extra, TEAM);
        let out = falcon(&root, &["channel", "post", "team", "x"]);
        assert!(!out.status.success(), "{extra}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("channels"),
            "{out:?}"
        );
    }
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\n[channels.team]\nlead = 'ghost'\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["channel", "post", "team", "x"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ghost"),
        "{out:?}"
    );
}
