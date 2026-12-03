#![cfg(all(unix, feature = "plane", feature = "mcp", feature = "worker-fake"))]

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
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
    fn start(root: &Path, agent: &str) -> Session {
        Session::spawn(root, agent, None)
    }

    /// A session whose worker named its task with `--task`, as Falcon's workers do.
    fn for_task(root: &Path, agent: &str, task: i64) -> Session {
        Session::spawn(root, agent, Some(task))
    }

    fn spawn(root: &Path, agent: &str, task: Option<i64>) -> Session {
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
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("no message from the MCP server");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], self.next_id, "{reply}");
        reply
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

    fn delegate(&mut self, to: &str, brief: &str) -> (String, bool) {
        self.call("delegate", json!({"to": to, "brief": brief}))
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

/// A Falcon root with `mcp = true`, a `[plane]` section and fake agents
/// given as `(name, response, delay_ms)`.
fn root(plane: &str, agents: &[(&str, &str, u64)]) -> TempDir {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\nmcp = true\n\n[plane]\n{plane}"),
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

fn enqueue(root: &TempDir, agent: &str, prompt: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root.path())
        .args(["enqueue", "--agent", agent, prompt])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn delegation_id(text: &str) -> i64 {
    text.split_whitespace()
        .find_map(|word| word.trim_end_matches([',', '.', ':']).parse().ok())
        .unwrap_or_else(|| panic!("no delegation id in {text}"))
}

#[test]
fn lead_delegates_ends_turn_and_is_woken_with_the_outcome() {
    let root = root(
        "max_delegation_depth = 3\n",
        &[
            ("capofila", "lead turn done", 1500),
            ("specialista", "the specialist outcome", 0),
        ],
    );
    enqueue(&root, "capofila", "plan the work");
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the lead turn",
        "SELECT status = 'running' FROM tasks WHERE id = 1",
    );

    // The lead, during its turn, delegates through its own MCP session.
    let brief = "Count the files in the report folder.";
    let mut lead = Session::start(root.path(), "capofila");
    let (text, error) = lead.delegate("specialista", brief);
    assert!(!error, "{text}");
    assert!(text.contains("End your turn"), "{text}");
    let id = delegation_id(&text);

    wait_for(
        &db,
        "the wake-up of the lead",
        "SELECT count(*) = 2 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
    );
    let specialist: Vec<(String, String)> = db
        .prepare("SELECT prompt, status FROM tasks WHERE agent = 'specialista'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        specialist,
        vec![(brief.to_owned(), "completed".to_owned())],
        "the specialist gets the brief and nothing else"
    );
    let (status, outcome): (String, String) = db
        .query_row(
            "SELECT status, outcome FROM delegations WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(outcome, "the specialist outcome");
    let wake: String = db
        .query_row(
            "SELECT prompt FROM tasks WHERE agent = 'capofila' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(wake.contains("the specialist outcome"), "{wake}");
    assert!(wake.contains(&format!("Delegation {id}")), "{wake}");

    // The lead reads the closed delegation too.
    let (text, error) = lead.call("task_status", json!({"delegation_id": id}));
    assert!(!error, "{text}");
    assert!(
        text.contains("completed") && text.contains("the specialist outcome"),
        "{text}"
    );
}

#[test]
fn specialist_cannot_delegate_back_to_its_sender() {
    let root = root(
        "",
        &[
            ("capofila", "x", 0),
            ("specialista", "y", 0),
            ("terzo", "z", 0),
        ],
    );
    let (text, error) =
        Session::start(root.path(), "capofila").delegate("specialista", "Check the logs.");
    assert!(!error, "{text}");
    let id = delegation_id(&text);

    let mut specialist = Session::start(root.path(), "specialista");
    let (text, error) = specialist.delegate("capofila", "You do it.");
    assert!(error, "{text}");
    assert!(text.contains("back"), "{text}");
    // Another agent is still fine.
    let (text, error) = specialist.delegate("terzo", "Help with the logs.");
    assert!(!error, "{text}");

    let db = db(&root);
    let (status, refused): (String, i64) = db
        .query_row(
            "SELECT (SELECT status FROM delegations WHERE id = ?1),
                    (SELECT count(*) FROM tasks WHERE agent = 'capofila')",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "open");
    assert_eq!(refused, 0, "a refused delegation queues no task");
}

#[test]
fn delegation_depth_stops_at_the_configured_maximum() {
    let root = root(
        "max_delegation_depth = 2\n",
        &[
            ("capofila", "a", 0),
            ("specialista", "b", 0),
            ("terzo", "c", 0),
            ("quarto", "d", 0),
        ],
    );
    let (text, error) = Session::start(root.path(), "capofila").delegate("specialista", "one");
    assert!(!error, "{text}");
    let (text, error) = Session::start(root.path(), "specialista").delegate("terzo", "two");
    assert!(!error, "{text}");
    let (text, error) = Session::start(root.path(), "terzo").delegate("quarto", "three");
    assert!(error, "{text}");
    assert!(text.contains("depth") && text.contains('2'), "{text}");

    let depths: Vec<i64> = db(&root)
        .prepare("SELECT depth FROM delegations ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(depths, [1, 2]);
}

#[test]
fn bad_plane_config_is_refused() {
    for plane in [
        "max_delegation_depth = 0\n",
        "max_delegations_per_task = 0\n",
        "max_depth = 3\n",
    ] {
        let root = root(plane, &[("capofila", "a", 0), ("specialista", "b", 0)]);
        let (text, error) = Session::start(root.path(), "capofila").delegate("specialista", "x");
        assert!(error, "{plane}: {text}");
        assert!(text.contains("[plane]"), "{text}");
    }
}

#[test]
fn reply_and_status_belong_to_sender_and_recipient() {
    let root = root(
        "",
        &[
            ("capofila", "lead woken", 0),
            ("specialista", "plain task text", 0),
            ("estraneo", "e", 0),
        ],
    );
    let mut lead = Session::start(root.path(), "capofila");
    let (text, _) = lead.delegate("specialista", "Write the summary.");
    let id = delegation_id(&text).to_string();
    let mut specialist = Session::start(root.path(), "specialista");
    let mut stranger = Session::start(root.path(), "estraneo");

    for (who, tool, arguments) in [
        (
            "stranger",
            "reply",
            json!({"delegation_id": id, "text": "mine"}),
        ),
        ("stranger", "task_status", json!({"delegation_id": id})),
        (
            "lead",
            "reply",
            json!({"delegation_id": id, "text": "self"}),
        ),
        (
            "specialist",
            "reply",
            json!({"delegation_id": "999", "text": "nope"}),
        ),
    ] {
        let session = match who {
            "stranger" => &mut stranger,
            "lead" => &mut lead,
            _ => &mut specialist,
        };
        let (text, error) = session.call(tool, arguments);
        assert!(error, "{tool}: {text}");
        assert!(
            !text.contains("mine") && !text.contains("Write the summary"),
            "{text}"
        );
    }

    let (text, error) = specialist.call("reply", json!({"delegation_id": id, "text": "draft"}));
    assert!(!error, "{text}");
    let (text, error) = specialist.call(
        "reply",
        json!({"delegation_id": id, "text": "final summary"}),
    );
    assert!(!error, "{text}");
    for session in [&mut lead, &mut specialist] {
        let (text, error) = session.call("task_status", json!({"delegation_id": id}));
        assert!(!error, "{text}");
        assert!(
            text.contains("open") && text.contains("final summary"),
            "{text}"
        );
    }

    // The reply, not the task's own text, is what wakes the lead, once.
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the wake-up of the lead",
        "SELECT count(*) = 1 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
    );
    thread::sleep(Duration::from_millis(800));
    let (outcome, wakes, prompt): (String, i64, String) = db
        .query_row(
            "SELECT d.outcome, (SELECT count(*) FROM tasks WHERE agent = 'capofila'), t.prompt
             FROM delegations d JOIN tasks t ON t.id = d.wake_task",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(outcome, "final summary");
    assert_eq!(wakes, 1);
    assert!(prompt.contains("final summary") && !prompt.contains("plain task text"));
}

#[test]
fn delegation_to_self_or_unknown_agent_is_refused() {
    let root = root("", &[("capofila", "a", 0), ("specialista", "b", 0)]);
    let mut lead = Session::start(root.path(), "capofila");
    for (to, expected) in [
        ("capofila", "yourself"),
        ("fantasma", "unknown"),
        ("../capofila", "unknown"),
    ] {
        let (text, error) = lead.delegate(to, "Do it.");
        assert!(error, "{to}: {text}");
        assert!(text.contains(expected), "{to}: {text}");
        assert!(!text.contains(&root.path().display().to_string()), "{text}");
    }
    let (text, error) = lead.delegate("specialista", " ");
    assert!(error, "{text}");
    // Refusals come before any write: no task, not even the tables.
    let tasks = db(&root).query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0));
    assert!(tasks.is_err() || tasks == Ok(0), "{tasks:?}");
}

#[test]
fn nested_delegation_answers_the_lead_after_the_sub_delegation() {
    let root = root(
        "",
        &[
            ("capofila", "lead woken", 0),
            ("specialista", "specialist answer", 1500),
            ("terzo", "third answer", 0),
        ],
    );
    let (text, _) = Session::start(root.path(), "capofila").delegate("specialista", "Big job.");
    let outer = delegation_id(&text);
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the specialist turn",
        "SELECT status = 'running' FROM tasks WHERE agent = 'specialista'",
    );
    // The specialist delegates part of the job during its turn, then ends it.
    let (text, error) = Session::start(root.path(), "specialista").delegate("terzo", "Small job.");
    assert!(!error, "{text}");
    let inner = delegation_id(&text);

    wait_for(
        &db,
        "the wake-up of the lead",
        "SELECT count(*) = 1 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
    );
    let order: Vec<(String, String)> = db
        .prepare("SELECT agent, status FROM tasks ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let agents: Vec<&str> = order.iter().map(|(agent, _)| agent.as_str()).collect();
    // The lead wakes only after the specialist was woken by the third agent.
    assert_eq!(agents, ["specialista", "terzo", "specialista", "capofila"]);
    let statuses: Vec<(i64, String, i64)> = db
        .prepare("SELECT id, status, task_id FROM delegations ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        statuses,
        [
            (outer, "completed".to_owned(), 3),
            (inner, "completed".to_owned(), 2)
        ]
    );
}

/// A delegated task the attempt cap gives up on (the daemon died while it ran)
/// still closes its delegation and wakes the lead.
#[test]
fn lead_is_woken_when_the_delegated_task_runs_out_of_attempts() {
    let root = root(
        "",
        &[
            ("capofila", "lead turn done", 0),
            ("specialista", "never delivered", 60_000),
        ],
    );
    // One attempt only, and a lease of one second.
    let config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("lease_seconds = 1\nmax_attempts = 1\n{config}"),
    )
    .unwrap();
    let db = db(&root);
    let mut lead = Session::start(root.path(), "capofila");
    let (text, error) = lead.delegate("specialista", "Wait for the slow answer.");
    assert!(!error, "{text}");
    let id = delegation_id(&text);

    // The daemon starts the specialist's task and dies in the middle of it.
    let mut daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the specialist task",
        "SELECT status = 'running' FROM tasks WHERE agent = 'specialista'",
    );
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    // The lease expires; the next daemon finds the task out of attempts.
    thread::sleep(Duration::from_millis(1500));
    let _daemon = Daemon::start(root.path());

    wait_for(
        &db,
        "the wake-up of the lead",
        "SELECT count(*) = 1 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
    );
    let (status, outcome): (String, String) = db
        .query_row(
            "SELECT status, outcome FROM delegations WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(outcome, "The task ended without a response.");
    let wake: String = db
        .query_row(
            "SELECT prompt FROM tasks WHERE agent = 'capofila'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(wake.contains("is failed"), "{wake}");
}

/// B11-1. The specialist also has another running task (a `falcon run` or Telegram
/// turn, newer than the delegated one). Its sub-delegation belongs to the task its
/// session named, so the lead is answered only after the third agent.
#[test]
fn sub_delegation_belongs_to_the_named_task_when_the_agent_runs_two() {
    let root = root(
        "",
        &[
            ("capofila", "lead woken", 0),
            ("specialista", "specialist answer", 1500),
            ("terzo", "third answer", 0),
        ],
    );
    let (text, _) = Session::start(root.path(), "capofila").delegate("specialista", "Big job.");
    let outer = delegation_id(&text);
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    wait_for(
        &db,
        "the specialist turn",
        "SELECT status = 'running' FROM tasks WHERE id = 1",
    );
    // A second running task of the specialist, outside the daemon.
    db.execute(
        "INSERT INTO tasks(agent, prompt, status) VALUES ('specialista', 'other chat', 'running')",
        [],
    )
    .unwrap();
    let (text, error) =
        Session::for_task(root.path(), "specialista", 1).delegate("terzo", "Small job.");
    assert!(!error, "{text}");
    let inner = delegation_id(&text);
    let origin: i64 = db
        .query_row(
            "SELECT origin_task FROM delegations WHERE id = ?1",
            [inner],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        origin, 1,
        "the sub-delegation belongs to the delegated task"
    );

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
    assert_eq!(
        agents,
        [
            "specialista",
            "specialista",
            "terzo",
            "specialista",
            "capofila"
        ],
        "the lead wakes after the third agent answered the specialist"
    );
    let (status, outcome): (String, String) = db
        .query_row(
            "SELECT status, outcome FROM delegations WHERE id = ?1",
            [outer],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(outcome, "specialist answer");
}

/// B11-2. The daemon stopped after the delegated task was marked completed and
/// before the wake-up: the next daemon wakes the lead, once.
#[test]
fn daemon_start_wakes_the_lead_of_a_task_finished_before_a_crash() {
    let root = root(
        "",
        &[("capofila", "lead woken", 0), ("specialista", "s", 0)],
    );
    let (text, error) =
        Session::start(root.path(), "capofila").delegate("specialista", "Quick job.");
    assert!(!error, "{text}");
    let id = delegation_id(&text);
    let db = db(&root);
    // What the daemon had committed when it died: the task done, the delegation open.
    db.execute("UPDATE tasks SET status = 'completed' WHERE id = 1", [])
        .unwrap();

    for _ in 0..2 {
        let daemon = Daemon::start(root.path());
        wait_for(
            &db,
            "the wake-up of the lead",
            "SELECT count(*) = 1 AND min(status = 'completed') FROM tasks WHERE agent = 'capofila'",
        );
        thread::sleep(Duration::from_millis(800));
        drop(daemon);
    }
    let (status, wakes): (String, i64) = db
        .query_row(
            "SELECT status, (SELECT count(*) FROM tasks WHERE agent = 'capofila')
             FROM delegations WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(wakes, 1, "one wake-up across two daemon starts");
}

/// M11-1. Work cannot go back up the chain through another agent:
/// lead -> specialist -> third -> lead is refused.
#[test]
fn delegation_back_up_the_chain_is_refused() {
    let root = root(
        "",
        &[
            ("capofila", "a", 0),
            ("specialista", "b", 0),
            ("terzo", "c", 0),
            ("quarto", "d", 0),
        ],
    );
    let (text, error) = Session::start(root.path(), "capofila").delegate("specialista", "one");
    assert!(!error, "{text}");
    let (text, error) = Session::start(root.path(), "specialista").delegate("terzo", "two");
    assert!(!error, "{text}");
    let mut third = Session::start(root.path(), "terzo");
    for up in ["capofila", "specialista"] {
        let (text, error) = third.delegate(up, "back");
        assert!(error, "{up}: {text}");
        assert!(text.contains("back") && text.contains(up), "{text}");
    }
    let (text, error) = third.delegate("quarto", "down");
    assert!(!error, "{text}");
    let count: i64 = db(&root)
        .query_row("SELECT count(*) FROM delegations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 3);
}

/// M11-2. A lead that delegates again at every wake-up stops at the cap of the task
/// that started the exchange.
#[test]
fn delegations_stop_at_the_cap_of_the_original_task() {
    let root = root(
        "max_delegations_per_task = 2
",
        &[
            ("capofila", "lead turn", 1500),
            ("specialista", "specialist answer", 0),
        ],
    );
    enqueue(&root, "capofila", "start");
    let db = db(&root);
    let _daemon = Daemon::start(root.path());
    let mut lead_task = 1;
    for round in 0..3 {
        wait_for(
            &db,
            "a lead turn",
            &format!("SELECT status = 'running' FROM tasks WHERE id = {lead_task}"),
        );
        let (text, error) =
            Session::for_task(root.path(), "capofila", lead_task).delegate("specialista", "again");
        if round < 2 {
            assert!(!error, "round {round}: {text}");
            let id = delegation_id(&text);
            wait_for(
                &db,
                "the wake-up",
                &format!("SELECT wake_task IS NOT NULL FROM delegations WHERE id = {id}"),
            );
            lead_task = db
                .query_row(
                    "SELECT wake_task FROM delegations WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
        } else {
            assert!(error, "{text}");
            assert!(
                text.contains("max_delegations_per_task") && text.contains('2'),
                "{text}"
            );
        }
    }
    let roots: Vec<i64> = db
        .prepare("SELECT root_task FROM delegations ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(roots, [1, 1]);
}
