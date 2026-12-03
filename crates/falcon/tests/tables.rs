#![cfg(all(unix, feature = "tables"))]

use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};
use tempfile::{TempDir, tempdir};

/// The Falcon MCP server spoken to over stdio, as an agent CLI would.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
}

impl Server {
    fn start(root: &Path, agent: &str, home: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", agent])
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Server {
            child,
            stdin,
            lines,
            next_id: 0,
        };
        let init = server.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        writeln!(
            server.stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("no message from the MCP server");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    fn call(&mut self, tool: &str, arguments: Value) -> (bool, String) {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned();
        (reply["result"]["isError"] == true, text)
    }

    fn ok(&mut self, tool: &str, arguments: Value) -> String {
        let (error, text) = self.call(tool, arguments);
        assert!(!error, "{tool} failed: {text}");
        text
    }

    fn refused(&mut self, tool: &str, arguments: Value) -> String {
        let (error, text) = self.call(tool, arguments);
        assert!(error, "{tool} should have failed: {text}");
        text
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A Falcon root plus an empty HOME, to show nothing is written outside the root.
fn root(extra_config: &str) -> (TempDir, TempDir) {
    let root = tempdir().unwrap();
    let home = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\n{extra_config}"),
    )
    .unwrap();
    (root, home)
}

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| panic!("not JSON: {text}"))
}

#[test]
fn table_tools_are_always_visible() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), "tester", home.path());

    let reply = server.request("tools/list", json!({}));
    let names: Vec<&str> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();

    for name in ["table_create", "table_read", "table_update"] {
        assert!(names.contains(&name), "{names:?}");
    }
}

#[test]
fn agent_creates_reads_and_updates_a_shared_table() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), "writer", home.path());

    server.ok(
        "table_create",
        json!({"name":"nota","columns":["titolo","testo","voto"]}),
    );
    let first = json_of(&server.ok(
        "table_update",
        json!({"name":"nota","row":{"titolo":"prima","testo":"ciao","voto":3}}),
    ));
    let second = json_of(&server.ok(
        "table_update",
        json!({"name":"nota","row":{"titolo":"seconda","voto":4.5}}),
    ));
    assert_eq!(first["inserted"], 1, "{first}");
    assert_eq!(second["inserted"], 2, "{second}");
    server.ok(
        "table_update",
        json!({"name":"nota","row":{"id":1,"testo":"aggiornato"}}),
    );

    // Another agent sees the same table.
    drop(server);
    let mut reader = Server::start(root.path(), "reader", home.path());
    let all = json_of(&reader.ok("table_read", json!({"name":"nota"})));
    assert_eq!(all["columns"], json!(["id", "titolo", "testo", "voto"]));
    assert_eq!(
        all["rows"],
        json!([[1, "prima", "aggiornato", 3], [2, "seconda", null, 4.5]])
    );
    assert_eq!(all["total"], 2);
    let filtered = json_of(&reader.ok(
        "table_read",
        json!({"name":"nota","where":{"titolo":"seconda"}}),
    ));
    assert_eq!(filtered["rows"], json!([[2, "seconda", null, 4.5]]));
    let page = json_of(&reader.ok("table_read", json!({"name":"nota","limit":1,"offset":1})));
    assert_eq!(page["rows"], json!([[2, "seconda", null, 4.5]]));
    let listing = reader.ok("table_read", json!({}));
    assert!(
        listing.contains("nota(titolo, testo, voto): 2 rows"),
        "{listing}"
    );

    // The rows are really in Falcon's database.
    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let rows: Vec<(i64, String, Option<String>)> = db
        .prepare("SELECT id, titolo, testo FROM shared_nota ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (1, "prima".to_owned(), Some("aggiornato".to_owned())),
            (2, "seconda".to_owned(), None)
        ]
    );
    let creator: String = db
        .query_row(
            "SELECT created_by FROM shared_tables WHERE name = 'nota'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(creator, "writer");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn invalid_names_and_values_are_refused() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), "tester", home.path());

    for name in [
        "Nota",
        "../x",
        "a/b",
        "x y",
        "nota;drop",
        "1nota",
        "",
        "sqlite_master",
        "tables",
    ] {
        let error = server.refused("table_create", json!({"name":name,"columns":["a"]}));
        assert!(error.contains("table name"), "{name}: {error}");
    }
    for column in ["id", "rowid", "Titolo", "a\"b", "a-b"] {
        let error = server.refused("table_create", json!({"name":"t","columns":[column]}));
        assert!(error.contains("column"), "{column}: {error}");
    }
    server.refused("table_create", json!({"name":"t","columns":["a","a"]}));
    server.refused("table_create", json!({"name":"t","columns":[]}));

    server.ok("table_create", json!({"name":"t","columns":["a"]}));
    // Same definition again is fine; a different one is not.
    server.ok("table_create", json!({"name":"t","columns":["a"]}));
    server.refused("table_create", json!({"name":"t","columns":["b"]}));
    let unknown = server.refused("table_read", json!({"name":"missing"}));
    assert!(unknown.contains("tables: t"), "{unknown}");
    server.refused("table_update", json!({"name":"t","row":{"b":1}}));
    server.refused("table_update", json!({"name":"t","row":{"a":{"nested":1}}}));
    server.refused("table_update", json!({"name":"t","row":{"id":99,"a":1}}));
    server.refused("table_read", json!({"name":"t","where":{"b":1}}));

    let db = Connection::open(root.path().join("falcon.db")).unwrap();
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'shared_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tables, ["shared_t", "shared_tables"]);
}

#[test]
fn caps_on_tables_rows_columns_and_sizes() {
    let (root, home) = root("[tables]\nmax_tables = 2\nmax_rows = 3\n");
    let mut server = Server::start(root.path(), "tester", home.path());

    let columns: Vec<String> = (0..33).map(|i| format!("c{i}")).collect();
    server.refused("table_create", json!({"name":"wide","columns":columns}));
    server.ok("table_create", json!({"name":"a","columns":["v"]}));
    server.ok("table_create", json!({"name":"b","columns":["v"]}));
    let error = server.refused("table_create", json!({"name":"c","columns":["v"]}));
    assert!(error.contains("2 tables"), "{error}");

    for i in 0..3 {
        server.ok("table_update", json!({"name":"a","row":{"v":i}}));
    }
    let full = server.refused("table_update", json!({"name":"a","row":{"v":4}}));
    assert!(full.contains("3 rows"), "{full}");
    server.ok(
        "table_update",
        json!({"name":"a","row":{"id":1,"v":"changed"}}),
    );

    let big = "x".repeat(5_000);
    server.refused("table_update", json!({"name":"b","row":{"v":big}}));
    server.refused("table_read", json!({"name":"a","limit":201}));
}

#[test]
fn unknown_tables_settings_are_refused() {
    let (root, home) = root("[tables]\nmax_rowz = 3\n");
    let mut server = Server::start(root.path(), "tester", home.path());

    let error = server.refused("table_create", json!({"name":"a","columns":["v"]}));

    assert!(error.contains("max_rowz"), "{error}");
}
