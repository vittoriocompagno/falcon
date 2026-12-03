#![cfg(all(unix, feature = "mcp"))]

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

/// The Falcon MCP server spoken to over stdio, as Claude or Codex would.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
}

impl Server {
    fn start(root: &Path) -> Server {
        Server::start_with_env(root, &[])
    }

    fn start_with_env(root: &Path, env: &[(&str, &Path)]) -> Server {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", "tester"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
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
        assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
        server.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        server
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn receive(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("no message from the MCP server");
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let reply = self.receive();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }

    fn tools(&mut self) -> Vec<Value> {
        let reply = self.request("tools/list", json!({}));
        reply["result"]["tools"].as_array().unwrap().clone()
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(reply: &Value) -> String {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {reply}"))
        .to_owned()
}

fn names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn skill(dir: &Path, name: &str, description: &str, body: &str) {
    fs::create_dir_all(dir.join(name)).unwrap();
    fs::write(
        dir.join(name).join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
    )
    .unwrap();
}

/// A Falcon root whose `falcon.toml` points at a skills folder outside it.
fn root_with_skills(extra_config: &str) -> (TempDir, TempDir) {
    let root = tempdir().unwrap();
    let skills = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!(
            "database = 'falcon.db'\nagents_dir = 'agents'\nskills_dir = '{}'\n{extra_config}",
            skills.path().display()
        ),
    )
    .unwrap();
    (root, skills)
}

#[test]
fn session_opens_with_skill_index_and_only_two_tools() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "alpha", "First skill line.", "Alpha body.");
    skill(
        skills.path(),
        "beta",
        &format!("\"{}\"", "Long description word ".repeat(20)),
        "Beta body.",
    );
    skill(&skills.path().join("alpha"), "nested", "Hidden layer.", "x");
    fs::create_dir_all(skills.path().join("not-a-skill")).unwrap();
    let mut server = Server::start(root.path());

    let tools = server.tools();

    assert_eq!(names(&tools), ["skill_load", "tools_open"]);
    let index = tools[0]["description"].as_str().unwrap();
    assert!(index.contains("alpha: First skill line."), "{index}");
    assert!(index.contains("beta: Long description word"), "{index}");
    assert!(!index.contains("Hidden layer."), "{index}");
    assert!(!index.contains("not-a-skill"), "{index}");
    let beta_line = index.lines().find(|l| l.contains("beta:")).unwrap();
    assert!(beta_line.chars().count() <= 90, "{beta_line}");
    assert!(
        serde_json::to_string(&tools).unwrap().len() < 2000,
        "session-open tool list must stay small"
    );
}

#[test]
fn skill_load_reads_the_skill_in_place_from_the_config_folder() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "alpha", "First.", "Alpha body v1.");
    skill(
        &skills.path().join("alpha"),
        "nested",
        "Second layer.",
        "Nested body.",
    );
    let mut server = Server::start(root.path());

    let first = text(&server.call("skill_load", json!({"name":"alpha"})));
    fs::write(skills.path().join("alpha/SKILL.md"), "Alpha body v2.").unwrap();
    let second = text(&server.call("skill_load", json!({"name":"alpha"})));
    let nested = text(&server.call("skill_load", json!({"name":"alpha/nested"})));

    assert!(first.contains("Alpha body v1."), "{first}");
    assert_eq!(second, "Alpha body v2.");
    assert!(nested.contains("Nested body."), "{nested}");
    let copies: Vec<_> = walk(root.path())
        .into_iter()
        .filter(|path| path.ends_with("SKILL.md"))
        .collect();
    assert!(copies.is_empty(), "skills copied into the root: {copies:?}");
}

#[test]
fn skills_dir_expands_home_and_resolves_relative_to_the_root() {
    let home = tempdir().unwrap();
    skill(
        &home.path().join("skills"),
        "homeskill",
        "From home.",
        "Home body.",
    );
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\nskills_dir = '~/skills'\n",
    )
    .unwrap();
    let mut server = Server::start_with_env(root.path(), &[("HOME", home.path())]);
    assert!(text(&server.call("skill_load", json!({"name":"homeskill"}))).contains("Home body."));
    drop(server);

    skill(
        &root.path().join("local-skills"),
        "rel",
        "Relative.",
        "Rel body.",
    );
    fs::write(
        root.path().join("falcon.toml"),
        "database = 'falcon.db'\nagents_dir = 'agents'\nskills_dir = 'local-skills'\n",
    )
    .unwrap();
    let mut server = Server::start(root.path());
    assert!(text(&server.call("skill_load", json!({"name":"rel"}))).contains("Rel body."));
}

#[test]
fn skill_load_rejects_names_outside_the_skills_folder() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "alpha", "First.", "Alpha body.");
    let outside = tempdir().unwrap();
    skill(outside.path(), "secret", "Secret.", "SECRET BODY");
    std::os::unix::fs::symlink(outside.path().join("secret"), skills.path().join("link")).unwrap();
    let mut server = Server::start(root.path());

    for name in [
        "../secret",
        "alpha/../../secret",
        "/etc",
        &outside.path().join("secret").display().to_string(),
        "link",
        "",
        ".",
    ] {
        let reply = server.call("skill_load", json!({ "name": name }));
        assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
        assert!(!text(&reply).contains("SECRET BODY"), "{name}");
    }
    assert!(
        !server.tools()[0]["description"]
            .as_str()
            .unwrap()
            .contains("link")
    );
}

#[test]
fn extra_tools_stay_hidden_until_opened_then_list_changed_is_sent() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "alpha", "First.", "Alpha body.");
    fs::write(skills.path().join("alpha/notes.md"), "Alpha notes.").unwrap();
    let mut server = Server::start(root.path());
    let opener = server.tools()[1]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(opener.contains("skill_file"), "{opener}");

    let hidden = server.call("skill_file", json!({"skill":"alpha","file":"notes.md"}));
    assert!(hidden.get("error").is_some(), "{hidden}");

    let opened = server.call("tools_open", json!({"name":"skill_file"}));
    assert_ne!(opened["result"]["isError"], true, "{opened}");
    let notification = server.receive();
    assert_eq!(notification["method"], "notifications/tools/list_changed");
    assert_eq!(names(&server.tools()), ["skill_load", "skill_file"]);
    let notes = text(&server.call("skill_file", json!({"skill":"alpha","file":"notes.md"})));
    assert_eq!(notes, "Alpha notes.");
    let escape = server.call("skill_file", json!({"skill":"alpha","file":"../../x"}));
    assert_eq!(escape["result"]["isError"], true, "{escape}");

    let unknown = server.call("tools_open", json!({"name":"nope"}));
    assert_eq!(unknown["result"]["isError"], true, "{unknown}");
}

#[test]
fn long_output_is_saved_to_a_file_with_excerpt_and_path() {
    let (root, skills) = root_with_skills("");
    let long = format!("HEAD{}TAIL", "word ".repeat(8_000));
    skill(skills.path(), "big", "Big.", &long);
    skill(skills.path(), "fits", "Fits.", &"word ".repeat(6_000));
    fs::create_dir_all(root.path().join("agents/tester")).unwrap();
    let mut server = Server::start(root.path());

    let fits = text(&server.call("skill_load", json!({"name":"fits"})));
    let reply = text(&server.call("skill_load", json!({"name":"big"})));

    assert!(
        fits.len() > 30_000 && !fits.contains("saved to"),
        "short output must stay inline"
    );
    assert!(reply.len() < 4_000, "reply is {} bytes", reply.len());
    assert!(reply.contains("HEAD"), "{reply}");
    let path = reply
        .lines()
        .find_map(|line| line.strip_prefix("Full output saved to: "))
        .unwrap_or_else(|| panic!("{reply}"));
    let path = Path::new(path);
    assert!(
        path.starts_with(root.path().canonicalize().unwrap()),
        "{path:?}"
    );
    assert!(!path.starts_with(root.path().canonicalize().unwrap().join("agents")));
    let saved = fs::read_to_string(path).unwrap();
    assert!(saved.ends_with("TAIL"));
    assert!(saved.contains(&long));
}

#[test]
fn output_cap_is_configurable() {
    let (root, skills) = root_with_skills("mcp_output_cap_tokens = 100\n");
    skill(skills.path(), "mid", "Mid.", &"x".repeat(1_000));
    let mut server = Server::start(root.path());

    let reply = text(&server.call("skill_load", json!({"name":"mid"})));

    assert!(reply.contains("Full output saved to: "), "{reply}");
}

#[test]
fn unknown_methods_get_json_rpc_errors_so_clients_fall_back() {
    let (root, _skills) = root_with_skills("");
    let mut server = Server::start(root.path());

    let discover = server.request("server/discover", json!({}));
    let ping = server.request("ping", json!({}));

    assert_eq!(discover["error"]["code"], -32601, "{discover}");
    assert_eq!(ping["result"], json!({}));
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}
