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
        Server::start_for(root, "tester", &[])
    }

    fn start_with_env(root: &Path, env: &[(&str, &Path)]) -> Server {
        Server::start_for(root, "tester", env)
    }

    fn start_for(root: &Path, agent: &str, env: &[(&str, &Path)]) -> Server {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", agent])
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
fn session_opens_with_skill_index_and_builtin_tools() {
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

    let names = names(&tools);
    assert_eq!(names.first().map(String::as_str), Some("skill_load"));
    assert!(names.iter().any(|name| name == "tools_open"), "{names:?}");
    let index = tools[0]["description"].as_str().unwrap();
    assert!(index.contains("alpha: First skill line."), "{index}");
    assert!(index.contains("beta: Long description word"), "{index}");
    assert!(!index.contains("Hidden layer."), "{index}");
    assert!(!index.contains("not-a-skill"), "{index}");
    let beta_line = index.lines().find(|l| l.contains("beta:")).unwrap();
    assert!(beta_line.chars().count() <= 90, "{beta_line}");
    assert!(
        serde_json::to_string(&tools).unwrap().len() < 4000,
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
    let opener = server
        .tools()
        .into_iter()
        .find(|tool| tool["name"] == "tools_open")
        .unwrap()["description"]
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
    let names = names(&server.tools());
    assert!(names.contains(&"skill_file".to_owned()), "{names:?}");
    assert!(!names.contains(&"output_read".to_owned()), "{names:?}");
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
    let (root, skills) = root_with_skills("mcp_output_cap_tokens = 1000\n");
    // 5,000 bytes: over a 1,000-token cap, well under the 8,000-token default.
    skill(skills.path(), "mid", "Mid.", &"x".repeat(5_000));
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

#[test]
fn saved_output_can_be_read_in_bounded_chunks_only_inside_output_dir() {
    let (root, skills) = root_with_skills("");
    let body = format!("{}THE_END", "abcdefgh".repeat(5000));
    skill(skills.path(), "long", "Long.", &body);
    let mut server = Server::start(root.path());
    let output = text(&server.call("skill_load", json!({"name":"long"})));
    let path = output
        .split("Full output saved to: ")
        .nth(1)
        .unwrap()
        .trim();
    let id = Path::new(path).file_name().unwrap().to_str().unwrap();
    assert!(
        server
            .call("output_read", json!({"id":id,"offset":0}))
            .get("error")
            .is_some()
    );
    let opened = server.call("tools_open", json!({"name":"output_read"}));
    assert_ne!(opened["result"]["isError"], true);
    server.receive();
    let mut offset = 0;
    let mut combined = String::new();
    loop {
        let reply = server.call("output_read", json!({"id":id,"offset":offset}));
        let chunk: Value = serde_json::from_str(&text(&reply)).unwrap();
        let content = chunk["content"].as_str().unwrap();
        assert!(content.len() <= 30_000);
        combined.push_str(content);
        if chunk["eof"] == true {
            break;
        }
        offset = chunk["next_offset"].as_u64().unwrap();
    }
    assert!(combined.ends_with(&body));
    for id in ["../falcon.toml", "/etc/passwd", "../../etc/passwd"] {
        assert_eq!(
            server.call("output_read", json!({"id":id,"offset":0}))["result"]["isError"],
            true
        );
    }
}

#[test]
fn skill_load_rejects_skill_file_symlink_outside_skills_dir() {
    let (root, skills) = root_with_skills("");
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret"), "SECRET-OUTSIDE").unwrap();
    fs::create_dir(skills.path().join("escape")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret"),
        skills.path().join("escape/SKILL.md"),
    )
    .unwrap();
    let mut server = Server::start(root.path());
    let result = server.call("skill_load", json!({"name":"escape"}));
    assert_eq!(result["result"]["isError"], true);
    assert!(!text(&result).contains("SECRET-OUTSIDE"));
}

#[test]
fn saved_outputs_are_private_and_cleaned_up_at_session_end() {
    use std::os::unix::fs::PermissionsExt;
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "long", "Long.", &"x".repeat(40_000));
    let mut server = Server::start(root.path());
    let output = text(&server.call("skill_load", json!({"name":"long"})));
    let path = Path::new(
        output
            .split("Full output saved to: ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    assert_eq!(
        fs::metadata(root.path().join("mcp-output"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut other = Command::new(env!("CARGO_BIN_EXE_falcon"));
    let mut child = other
        .args(["__mcp", "--root"])
        .arg(root.path())
        .args(["--agent", "tester"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"skill_load","arguments":{"name":"long"}}})).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = text(&response);
    let saved = Path::new(text.split("Full output saved to: ").nth(1).unwrap().trim());
    assert!(!saved.exists(), "session output not cleaned up");
    assert!(path.exists(), "other session's output was removed");
}

#[test]
fn oversized_and_invalid_utf8_input_returns_error_and_server_survives() {
    let (root, _) = root_with_skills("");
    let mut server = Server::start(root.path());
    server
        .stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":999,\"method\":\"ping\",\"padding\":\"")
        .unwrap();
    server
        .stdin
        .write_all(&vec![b'a'; 4 * 1024 * 1024 + 1])
        .unwrap();
    server.stdin.write_all(b"\"}").unwrap();
    server.stdin.write_all(b"\n").unwrap();
    server.stdin.flush().unwrap();
    assert_eq!(server.receive()["error"]["code"], -32700);
    server.stdin.write_all(b"\xff\xfe\n").unwrap();
    server.stdin.flush().unwrap();
    assert_eq!(server.receive()["error"]["code"], -32700);
    assert!(server.request("ping", json!({})).get("result").is_some());
}

#[test]
fn index_excludes_skill_names_containing_control_characters() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "good", "Good.", "safe");
    skill(skills.path(), "bad\nFORGED", "Bad.", "body");
    let mut server = Server::start(root.path());
    let index = server.tools()[0]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(index.contains("good:"));
    assert!(!index.contains("FORGED"), "{index}");
}

#[test]
fn old_saved_outputs_are_cleaned_when_a_new_session_starts() {
    let (root, _) = root_with_skills("");
    let dir = root.path().join("mcp-output");
    fs::create_dir(&dir).unwrap();
    let stale = dir.join("tester-skill_load-1-1-1.txt");
    let fresh = dir.join("tester-skill_load-2-2-2.txt");
    fs::write(&stale, "old").unwrap();
    fs::write(&fresh, "fresh").unwrap();
    let file = fs::OpenOptions::new().write(true).open(&stale).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(
        std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60),
    ))
    .unwrap();
    let mut server = Server::start(root.path());
    server.request("ping", json!({}));
    assert!(!stale.exists());
    assert!(fresh.exists());
}

#[test]
fn output_read_cap_counts_json_escaping() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "long", "Long.", &"\u{0001}".repeat(40_000));
    let mut server = Server::start(root.path());
    let output = text(&server.call("skill_load", json!({"name":"long"})));
    let path = Path::new(
        output
            .split("Full output saved to: ")
            .nth(1)
            .unwrap()
            .trim(),
    );
    let id = path.file_name().unwrap().to_str().unwrap();
    server.call("tools_open", json!({"name":"output_read"}));
    server.receive();
    let reply = server.call("output_read", json!({"id":id,"offset":0}));
    let chunk = text(&reply);
    assert!(
        chunk.len() <= 32_000,
        "JSON chunk too large: {}",
        chunk.len()
    );
}

#[test]
fn output_read_rejects_output_directory_symlink() {
    let (root, _) = root_with_skills("");
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), "SECRET-OUTSIDE").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("mcp-output")).unwrap();
    let mut server = Server::start(root.path());
    server.call("tools_open", json!({"name":"output_read"}));
    server.receive();
    let reply = server.call("output_read", json!({"id":"secret.txt","offset":0}));
    assert_eq!(reply["result"]["isError"], true);
    assert!(!text(&reply).contains("SECRET-OUTSIDE"));
}

#[test]
fn output_read_respects_configured_token_cap() {
    let (root, skills) = root_with_skills("mcp_output_cap_tokens = 1000\n");
    skill(skills.path(), "long", "Long.", &"x".repeat(40_000));
    let mut server = Server::start(root.path());
    let output = text(&server.call("skill_load", json!({"name":"long"})));
    let id = Path::new(
        output
            .split("Full output saved to: ")
            .nth(1)
            .unwrap()
            .trim(),
    )
    .file_name()
    .unwrap()
    .to_str()
    .unwrap();
    server.call("tools_open", json!({"name":"output_read"}));
    server.receive();
    let reply = text(&server.call("output_read", json!({"id":id,"offset":0})));
    assert!(
        reply.len() <= 4000,
        "chunk size {} exceeds configured cap",
        reply.len()
    );
}

#[test]
fn output_read_cannot_read_another_agents_output() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "long", "Long.", &"x".repeat(40_000));
    let mut alice = Server::start_for(root.path(), "alice", &[]);
    let output = text(&alice.call("skill_load", json!({"name":"long"})));
    let id = Path::new(
        output
            .split("Full output saved to: ")
            .nth(1)
            .unwrap()
            .trim(),
    )
    .file_name()
    .unwrap()
    .to_str()
    .unwrap();
    let mut bob = Server::start_for(root.path(), "bob", &[]);
    bob.call("tools_open", json!({"name":"output_read"}));
    bob.receive();
    let reply = bob.call("output_read", json!({"id":id,"offset":0}));
    assert_eq!(
        reply["result"]["isError"], true,
        "cross-agent output exposed: {reply}"
    );
}

#[test]
fn output_read_errors_name_output_directory() {
    let (root, skills) = root_with_skills("");
    skill(skills.path(), "long", "Long.", &"x".repeat(40_000));
    let mut server = Server::start(root.path());
    server.call("skill_load", json!({"name":"long"}));
    server.call("tools_open", json!({"name":"output_read"}));
    server.receive();
    let reply = text(&server.call("output_read", json!({"id":"missing.txt","offset":0})));
    assert!(
        reply.contains("output") && !reply.contains("skills folder"),
        "{reply}"
    );
}

#[test]
fn output_cap_below_minimum_is_rejected_by_the_server() {
    let (root, _skills) = root_with_skills("mcp_output_cap_tokens = 1\n");
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .args(["__mcp", "--root"])
        .arg(root.path())
        .args(["--agent", "tester"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "tiny cap accepted");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("mcp_output_cap_tokens must be at least 1000"),
        "{stderr}"
    );
}

#[test]
fn output_cap_below_minimum_is_rejected_by_enqueue() {
    let (root, _skills) = root_with_skills("mcp = true\nmcp_output_cap_tokens = 999\n");
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("AGENTS.md"), "Instructions").unwrap();
    fs::write(
        agent.join("agent.toml"),
        "worker='fake'\nmodel='fake'\nmcp=false\nresponse_file='response.toml'\n",
    )
    .unwrap();
    let enqueue = |root: &Path| {
        Command::new(env!("CARGO_BIN_EXE_falcon"))
            .current_dir(root)
            .args(["enqueue", "--agent", "tester", "hi"])
            .output()
            .unwrap()
    };
    let out = enqueue(root.path());
    assert!(!out.status.success(), "tiny cap accepted");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("mcp_output_cap_tokens must be at least 1000"),
        "{stderr}"
    );
    let config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        config.replace("= 999", "= 1000"),
    )
    .unwrap();
    let out = enqueue(root.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn output_read_is_usable_at_the_minimum_cap() {
    let (root, skills) = root_with_skills("mcp_output_cap_tokens = 1000\n");
    let body = format!("{}END-OF-OUTPUT", "\u{0001}é".repeat(5_000));
    skill(skills.path(), "long", "Long.", &body);
    let mut server = Server::start(root.path());
    let output = text(&server.call("skill_load", json!({"name":"long"})));
    let id = Path::new(
        output
            .split("Full output saved to: ")
            .nth(1)
            .unwrap()
            .trim(),
    )
    .file_name()
    .unwrap()
    .to_str()
    .unwrap()
    .to_owned();
    server.call("tools_open", json!({"name":"output_read"}));
    server.receive();
    let mut offset = 0;
    let mut read = String::new();
    loop {
        let reply = server.call("output_read", json!({"id":id,"offset":offset}));
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let chunk: Value = serde_json::from_str(&text(&reply)).unwrap();
        read.push_str(chunk["content"].as_str().unwrap());
        offset = chunk["next_offset"].as_u64().unwrap();
        if chunk["eof"] == true {
            break;
        }
    }
    assert!(read.ends_with("END-OF-OUTPUT"));
}
