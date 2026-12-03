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
        Self::start_in(root, home, &[])
    }

    /// The server with extra arguments, such as `--workdir` for a sandboxed
    /// worker.
    fn start_in(root: &Path, home: &Path, extra: &[&std::ffi::OsStr]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_falcon"))
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", "publisher"])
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
fn without_ok_it_only_plans_and_asks_the_user() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());
    let before = snapshot(root.path());

    let (error, text) = server.publish(json!({"dir":"site"}));

    assert!(!error, "{text}");
    assert!(text.contains("2 files"), "{text}");
    assert!(text.contains("26 bytes"), "{text}");
    assert!(text.contains("index.html"), "{text}");
    assert!(text.contains("css/style.css"), "{text}");
    assert!(text.contains("Not published"), "{text}");
    assert!(text.contains("ask_user"), "{text}");
    assert!(text.contains("confirmed = true"), "{text}");
    drop(server);
    assert_eq!(snapshot(root.path()), before);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn confirmed_without_account_says_what_is_missing() {
    let (root, home) = root("");
    let mut server = Server::start(root.path(), home.path());
    let before = snapshot(root.path());

    let (error, text) = server.publish(json!({"dir":"site","confirmed":true}));

    assert!(error, "{text}");
    assert!(text.contains("cloudflare_account"), "{text}");
    assert!(text.contains("api_token_env"), "{text}");
    assert!(text.contains("[sites]"), "{text}");
    assert!(text.contains("nothing was published"), "{text}");
    drop(server);
    assert_eq!(snapshot(root.path()), before);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn confirmed_with_account_still_uploads_nothing() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_CF_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());

    let (error, text) = server.publish(json!({"dir":"site","confirmed":true}));

    assert!(error, "{text}");
    assert!(text.contains("not implemented"), "{text}");
    assert!(text.contains("nothing was published"), "{text}");
    assert!(!text.contains("not-a-real-token"), "{text}");
}

#[test]
fn missing_token_variable_is_named() {
    let (root, home) = root(
        "[sites]\ncloudflare_account = 'example-account'\napi_token_env = 'FALCON_TEST_UNSET_TOKEN'\n",
    );
    let mut server = Server::start(root.path(), home.path());

    let (error, text) = server.publish(json!({"dir":"site","confirmed":true}));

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
