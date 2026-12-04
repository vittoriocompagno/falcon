#![cfg(all(unix, feature = "mcp", feature = "worker-fake"))]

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

/// A Falcon root with `mcp = true` and fake agents `(name, response, delay_ms)`.
fn root(agents: &[(&str, &str, u64)]) -> TempDir {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\nmcp = true\n",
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

/// `falcon <args>` in the root, as the user at the terminal `user`.
fn falcon(root: &TempDir, user: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .env("USER", user)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn approval_id(text: &str) -> i64 {
    text.split_whitespace()
        .find_map(|word| word.trim_end_matches(['.', ':']).parse().ok())
        .unwrap_or_else(|| panic!("no approval id in {text}"))
}

/// Criterion 1: the action waits with no deadline, across daemon restarts, until
/// the user answers; then the agent is woken once with the answer.
#[test]
fn approval_waits_without_deadline_across_daemon_restarts() {
    let root = root(&[("capofila", "turn done", 1500)]);
    stdout(&falcon(
        &root,
        "x",
        &["enqueue", "--agent", "capofila", "deploy"],
    ));
    let db = db(&root);
    let daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the turn",
        "SELECT status = 'running' FROM tasks WHERE id = 1",
    );
    let (text, error) = Session::start(root.path(), "capofila", Some(1)).call(
        "ask_user",
        json!({"question": "Delete the old backups in /srv/backup?"}),
    );
    assert!(!error, "{text}");
    assert!(text.contains("End your turn"), "{text}");
    let id = approval_id(&text);
    wait_for(
        &db,
        "the end of the turn",
        "SELECT status = 'completed' FROM tasks WHERE id = 1",
    );

    // Two daemon restarts and some idle time: nothing expires, nothing runs.
    drop(daemon);
    for _ in 0..2 {
        let daemon = Daemon::start(root.path());
        thread::sleep(Duration::from_millis(1500));
        drop(daemon);
    }
    let (status, tasks): (String, i64) = db
        .query_row(
            "SELECT status, (SELECT count(*) FROM tasks) FROM approvals WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(tasks, 1, "no wake-up before the answer");
    let list = stdout(&falcon(&root, "x", &["approvals"]));
    assert!(
        list.contains(&format!("{id}\tcapofila\task_user\t")) && list.contains("old backups"),
        "{list}"
    );

    let _daemon = Daemon::start(root.path());
    let out = stdout(&falcon(&root, "vittorio", &["approve", &id.to_string()]));
    assert!(out.contains("approved"), "{out}");
    wait_for(
        &db,
        "the wake-up",
        "SELECT count(*) = 2 AND min(status = 'completed') FROM tasks",
    );
    let wake: String = db
        .query_row("SELECT prompt FROM tasks WHERE id = 2", [], |r| r.get(0))
        .unwrap();
    assert!(
        wake.contains(&format!("Approval {id}"))
            && wake.contains("approved")
            && wake.contains("old backups"),
        "{wake}"
    );
    assert!(stdout(&falcon(&root, "x", &["approvals"])).contains("no pending"));
}

/// Criterion 2: yes and no are stored with who answered, how and when; an
/// answer is final.
#[test]
fn yes_and_no_are_recorded_with_who_and_when() {
    let root = root(&[("capofila", "x", 0)]);
    let mut lead = Session::start(root.path(), "capofila", None);
    let first = approval_id(
        &lead
            .call("ask_user", json!({"question": "Send the invoice?"}))
            .0,
    );
    let second = approval_id(
        &lead
            .call("ask_user", json!({"question": "Drop table t?"}))
            .0,
    );

    stdout(&falcon(&root, "vittorio", &["approve", &first.to_string()]));
    stdout(&falcon(&root, "marta", &["deny", &second.to_string()]));

    let db = db(&root);
    let rows: Vec<(i64, String, String, String, String, i64)> = db
        .prepare(
            "SELECT id, status, decided_by, decided_via, decided_at, wake_task FROM approvals ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2.as_str(), rows[0].3.as_str()),
        ("approved", "vittorio", "terminal")
    );
    assert_eq!(
        (rows[1].1.as_str(), rows[1].2.as_str(), rows[1].3.as_str()),
        ("denied", "marta", "terminal")
    );
    for row in &rows {
        assert!(row.4.starts_with("20") && row.4.ends_with('Z'), "{}", row.4);
    }
    let denied: String = db
        .query_row("SELECT prompt FROM tasks WHERE id = ?1", [rows[1].5], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(
        denied.contains("denied") && denied.contains("marta") && denied.contains("Do not"),
        "{denied}"
    );

    // A decided approval cannot be answered again, and unknown ids are refused.
    for (args, expected) in [
        (
            vec!["deny".to_owned(), first.to_string()],
            "already approved",
        ),
        (
            vec!["approve".to_owned(), "999".to_owned()],
            "no approval 999",
        ),
        (
            vec!["approve".to_owned(), "abc".to_owned()],
            "must be a number",
        ),
    ] {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = falcon(&root, "vittorio", &args);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(expected),
            "{out:?}"
        );
    }
    let tasks: i64 = db
        .query_row("SELECT count(*) FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tasks, 2, "one wake-up per answer");
}

#[test]
fn empty_question_is_refused() {
    let root = root(&[("capofila", "x", 0)]);
    let (text, error) =
        Session::start(root.path(), "capofila", None).call("ask_user", json!({"question": "  "}));
    assert!(error, "{text}");
}

/// A specialist that asks for an approval during a delegated task answers its
/// lead only after the user's answer and its own wake-up.
#[cfg(feature = "plane")]
#[test]
fn delegation_waits_for_the_specialists_approval() {
    let root = root(&[
        ("capofila", "lead woken", 0),
        ("specialista", "asked the user", 1500),
    ]);
    let (text, error) = Session::start(root.path(), "capofila", None).call(
        "delegate",
        json!({"to": "specialista", "brief": "Rotate the keys."}),
    );
    assert!(!error, "{text}");
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the specialist turn",
        "SELECT status = 'running' FROM tasks WHERE id = 1",
    );
    let id = approval_id(
        &Session::start(root.path(), "specialista", Some(1))
            .call("ask_user", json!({"question": "Rotate production keys?"}))
            .0,
    );
    wait_for(
        &db,
        "the end of the turn",
        "SELECT status = 'completed' FROM tasks WHERE id = 1",
    );
    thread::sleep(Duration::from_millis(800));
    let open: String = db
        .query_row("SELECT status FROM delegations WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        open, "open",
        "the lead is not woken while the approval waits"
    );

    stdout(&falcon(&root, "vittorio", &["approve", &id.to_string()]));
    wait_for(
        &db,
        "the wake-up of the lead",
        "SELECT count(*) = 1 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
    );
    let agents: Vec<String> = db
        .prepare("SELECT agent FROM tasks ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(agents, ["specialista", "specialista", "capofila"]);
}

/// M14-1. Control characters in a question cannot rewrite the terminal.
#[test]
fn approvals_list_strips_control_characters() {
    let root = root(&[("capofila", "x", 0)]);
    Session::start(root.path(), "capofila", None).call(
        "ask_user",
        json!({"question": "harmless\u{1b}[2K\u{1b}[1Gfake line\r overwritten\u{7}"}),
    );
    let list = stdout(&falcon(&root, "x", &["approvals"]));
    assert!(list.contains("harmless"), "{list}");
    assert!(
        !list
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "{list:?}"
    );
}

/// M14-2: bidirectional controls (a right-to-left override can show "deny" as
/// "approve" backwards) are shown as spaces too.
#[test]
fn approvals_list_strips_bidirectional_controls() {
    let root = root(&[("capofila", "x", 0)]);
    Session::start(root.path(), "capofila", None).call(
        "ask_user",
        json!({"question": "pay 10 EUR\u{202E}0001\u{202C} \u{2066}x\u{2069}\u{200F}\u{2028}y"}),
    );
    let list = stdout(&falcon(&root, "x", &["approvals"]));
    assert!(list.contains("pay 10 EUR"), "{list}");
    for c in [
        '\u{202E}', '\u{202C}', '\u{2066}', '\u{2069}', '\u{200F}', '\u{2028}',
    ] {
        assert!(!list.contains(c), "{c:?} in {list:?}");
    }
}

/// M14-3: zero-width characters (U+200B-U+200D, U+2060, U+FEFF) can hide text
/// in a question; they are shown as spaces too.
#[test]
fn approvals_list_strips_zero_width_characters() {
    let root = root(&[("capofila", "x", 0)]);
    Session::start(root.path(), "capofila", None).call(
        "ask_user",
        json!({"question": "delete\u{200B}all\u{FEFF} files\u{200C}\u{200D}\u{2060}?"}),
    );
    let list = stdout(&falcon(&root, "x", &["approvals"]));
    assert!(list.contains("delete all  files"), "{list:?}");
    for c in ['\u{200B}', '\u{200C}', '\u{200D}', '\u{2060}', '\u{FEFF}'] {
        assert!(!list.contains(c), "{c:?} in {list:?}");
    }
}
