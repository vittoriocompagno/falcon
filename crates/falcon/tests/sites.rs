#![cfg(all(unix, feature = "sites"))]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};
use tempfile::{TempDir, tempdir};

/// The Falcon MCP server spoken to over stdio, as an agent CLI would.
struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Server {
    fn start(root: &Path, home: &Path) -> Server {
        Server::start_as(root, home, "publisher")
    }

    fn start_as(root: &Path, home: &Path, agent: &str) -> Server {
        Server::start_with(root, home, agent, &[])
    }

    /// The server with extra arguments, such as `--workdir` for a sandboxed
    /// worker.
    fn start_in(root: &Path, home: &Path, extra: &[&std::ffi::OsStr]) -> Server {
        Server::start_with(root, home, "publisher", extra)
    }

    fn start_with(root: &Path, home: &Path, agent: &str, extra: &[&std::ffi::OsStr]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", agent])
            .args(extra)
            .env("HOME", home)
            .env("FALCON_TEST_CF_TOKEN", "not-a-real-token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut server = Server {
            child,
            stdin,
            stdout,
            next_id: 0,
        };
        server.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
        );
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let message = json!({"jsonrpc":"2.0","id":self.next_id,"method":method,"params":params});
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], self.next_id, "{reply}");
        reply
    }

    fn publish(&mut self, arguments: Value) -> (bool, String) {
        let reply = self.request(
            "tools/call",
            json!({"name":"site_publish","arguments":arguments}),
        );
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {reply}"))
            .to_owned();
        (reply["result"]["isError"] == true, text)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A Falcon root with a small static site in `site/`, plus an empty HOME.
fn root(extra_config: &str) -> (TempDir, TempDir) {
    let root = tempdir().unwrap();
    let home = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\n{extra_config}"),
    )
    .unwrap();
    fs::create_dir_all(root.path().join("site/css")).unwrap();
    fs::write(root.path().join("site/index.html"), "<h1>ciao</h1>").unwrap();
    fs::write(root.path().join("site/css/style.css"), "h1{color:red}").unwrap();
    (root, home)
}

/// `falcon approve|deny <id>` in the root, as the user at the terminal.
fn decide(root: &Path, verb: &str, id: i64) {
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .env("USER", "vittorio")
        .args([verb, &id.to_string()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `falcon approvals` in the root.
fn approvals(root: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .arg("approvals")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Every path under `dir`, to show a call changed nothing.
fn snapshot(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                pending.push(entry.path());
            }
            found.push((entry.path(), meta.len()));
        }
    }
    found.sort();
    found
}

#[test]
fn site_tool_is_always_visible() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());

    let reply = server.request("tools/list", json!({}));

    let names: Vec<&str> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"site_publish"), "{names:?}");
}

#[test]
fn without_approval_it_plans_and_asks_the_user() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());
    let before = snapshot(&root.path().join("site"));

    let (error, text) = server.publish(json!({"dir":"site"}));

    assert!(!error, "{text}");
    assert!(text.contains("2 files"), "{text}");
    assert!(text.contains("26 bytes"), "{text}");
    assert!(text.contains("index.html"), "{text}");
    assert!(text.contains("css/style.css"), "{text}");
    assert!(text.contains("Not published"), "{text}");
    assert!(text.contains("Approval 1 requested"), "{text}");
    assert!(text.contains("falcon approve 1"), "{text}");
    drop(server);
    assert_eq!(snapshot(&root.path().join("site")), before);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    let pending = approvals(root.path());
    assert!(pending.contains("1\tpublisher\tsite_publish"), "{pending}");
}

/// The model cannot approve itself: `confirmed = true` is refused.
#[test]
fn confirmed_from_the_model_is_refused() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());

    let (error, text) = server.publish(json!({"dir":"site","confirmed":true}));

    assert!(error, "{text}");
    assert!(text.contains("confirmed is not accepted"), "{text}");
    assert!(!text.contains("not implemented"), "{text}");
}

#[test]
fn pending_denied_foreign_or_unknown_approvals_publish_nothing() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));

    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));
    assert!(error && text.contains("still waiting"), "{text}");

    decide(root.path(), "deny", 1);
    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));
    assert!(error && text.contains("denied"), "{text}");

    for id in [json!(2), json!("abc")] {
        let (error, text) = server.publish(json!({"dir":"site","approval_id":id}));
        assert!(error, "{text}");
    }
    // Another agent's approval does not count.
    let mut other = Server::start_as(root.path(), home.path(), "intruso");
    other.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 2);
    let (error, text) = server.publish(json!({"dir":"site","approval_id":2}));
    assert!(
        error && text.contains("no site_publish approval 2"),
        "{text}"
    );
}

#[test]
fn approved_without_account_says_what_is_missing() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);
    let before = snapshot(&root.path().join("site"));

    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));

    assert!(error, "{text}");
    assert!(text.contains("cloudflare_account"), "{text}");
    assert!(text.contains("api_token_env"), "{text}");
    assert!(text.contains("[sites]"), "{text}");
    assert!(text.contains("nothing was published"), "{text}");
    drop(server);
    assert_eq!(snapshot(&root.path().join("site")), before);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn approved_with_account_still_uploads_nothing() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);

    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));

    assert!(error, "{text}");
    assert!(text.contains("not implemented"), "{text}");
    assert!(text.contains("nothing was published"), "{text}");
    assert!(!text.contains("not-a-real-token"), "{text}");
}

/// The yes covers the plan the user saw: a changed site needs a new approval.
#[test]
fn approval_does_not_cover_a_changed_site() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);
    fs::write(root.path().join("site/extra.js"), "alert(1)").unwrap();

    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));

    assert!(error, "{text}");
    assert!(text.contains("changed after approval 1"), "{text}");
}

#[test]
fn missing_token_variable_is_named() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_UNSET_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());

    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);
    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));

    assert!(error, "{text}");
    assert!(
        text.contains("FALCON_TEST_UNSET_TOKEN is not set"),
        "{text}"
    );
    assert!(text.contains("keytwig"), "{text}");
}

#[test]
fn folders_outside_the_root_or_not_static_are_refused() {
    let (root, home) = root("");
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("index.html"), "x").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
    fs::create_dir(root.path().join("withlink")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("index.html"),
        root.path().join("withlink/index.html"),
    )
    .unwrap();
    fs::create_dir(root.path().join("secret")).unwrap();
    fs::write(root.path().join("secret/index.html"), "x").unwrap();
    fs::write(root.path().join("secret/.env"), "x").unwrap();
    fs::create_dir(root.path().join("script")).unwrap();
    fs::write(root.path().join("script/run.sh"), "x").unwrap();
    fs::create_dir(root.path().join("empty")).unwrap();
    let mut server = Server::start(root.path(), home.path());

    for (dir, expected) in [
        ("..", "subfolder of your working directory"),
        ("site/../..", "subfolder of your working directory"),
        ("/etc", "subfolder of your working directory"),
        ("", "subfolder of your working directory"),
        (".", "subfolder of your working directory"),
        ("linked", "symlink"),
        ("withlink", "symlink"),
        ("secret", ".env"),
        ("script", "run.sh"),
        ("empty", "no files"),
        ("missing", "missing"),
    ] {
        let (error, text) = server.publish(json!({"dir": dir}));
        assert!(error, "{dir}: {text}");
        assert!(text.contains(expected), "{dir}: {text}");
    }
    let (error, text) = server.publish(json!({"dir":"site","confirmed":"yes"}));
    assert!(error, "{text}");
    assert!(text.contains("confirmed"), "{text}");
}

#[test]
fn caps_on_files_and_bytes() {
    for (config, expected) in [
        ("[sites]\nmax_files = 1\n", "max_files"),
        ("[sites]\nmax_bytes = 20\n", "max_bytes"),
    ] {
        let (dir, home) = root(config);
        let mut server = Server::start(dir.path(), home.path());
        let (error, text) = server.publish(json!({"dir":"site"}));
        assert!(error, "{text}");
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
fn unknown_sites_settings_are_refused() {
    let (root, home) = root("[sites]\napi_token = 'x'\n");
    let mut server = Server::start(root.path(), home.path());

    let (error, text) = server.publish(json!({"dir":"site"}));

    assert!(error, "{text}");
    assert!(text.contains("api_token"), "{text}");
}

/// D14-1. A file rewritten after the yes with the same name and size is a
/// different site: the approval does not cover it.
#[test]
fn approval_does_not_cover_same_size_content() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let index = root.path().join("site/index.html");
    let before = fs::read(&index).unwrap();
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);
    let mut after = before.clone();
    after[0] ^= 1;
    fs::write(&index, &after).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().len(), before.len() as u64);

    let (error, text) = server.publish(json!({"dir":"site","approval_id":1}));

    assert!(error, "{text}");
    assert!(text.contains("changed after approval 1"), "{text}");
}

/// D14-3. One yes covers one action.
#[test]
fn approval_is_used_once() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());
    server.publish(json!({"dir":"site"}));
    decide(root.path(), "approve", 1);

    let (_, first) = server.publish(json!({"dir":"site","approval_id":1}));
    assert!(first.contains("not implemented"), "{first}");
    let (error, second) = server.publish(json!({"dir":"site","approval_id":1}));
    assert!(error, "{second}");
    assert!(second.contains("already used"), "{second}");
}

/// M15-5: for a sandboxed worker the site folder is looked up in its working
/// directory, so `site_publish` neither sees nor names files of the Falcon root
/// (agents, configuration) that the worker cannot see.
#[test]
fn sandboxed_worker_publishes_only_from_its_working_directory() {
    let (root, home) = root("");
    fs::create_dir_all(root.path().join("agents/other")).unwrap();
    fs::write(root.path().join("agents/other/secret-plan.html"), "x").unwrap();
    let work = root.path().join("work/publisher");
    fs::create_dir_all(work.join("site")).unwrap();
    fs::write(work.join("site/index.html"), "<h1>from work</h1>").unwrap();
    let mut server = Server::start_in(
        root.path(),
        home.path(),
        &["--workdir".as_ref(), work.as_os_str()],
    );
    for dir in ["agents", "agents/other"] {
        let (error, text) = server.publish(json!({ "dir": dir }));
        assert!(error, "{dir}: {text}");
        assert!(!text.contains("secret-plan"), "{dir}: {text}");
        assert!(text.contains("missing"), "{dir}: {text}");
    }
    let (error, text) = server.publish(json!({"dir":"site"}));
    assert!(!error, "{text}");
    assert!(text.contains("index.html"), "{text}");
}
