#![cfg(all(unix, feature = "websearch"))]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};
use tempfile::{TempDir, tempdir};

/// `[websearch]` line that lets `web_open` read the loopback test servers.
const LOCAL: &str = "web_open_allow_private = true\n";

/// Name of the variable the tests use for the Tavily key.
const KEY_ENV: &str = "FALCON_TEST_TAVILY_KEY";

/// One request seen by a fake server.
struct Seen {
    head: String,
    body: String,
}

/// Serves `responses` in order, one per connection, on a loopback port.
/// Returns the base URL and the requests it received.
fn serve(responses: Vec<(u16, &'static str, String)>) -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, seen) = mpsc::channel();
    thread::spawn(move || {
        for (status, content_type, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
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
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while buffer.len() < header_end + length {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                buffer.extend_from_slice(&chunk[..n]);
            }
            let request_body = String::from_utf8_lossy(&buffer[header_end..]).into_owned();
            let _ = sender.send(Seen {
                head,
                body: request_body,
            });
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, seen)
}

/// A loopback URL where nothing listens.
fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn json_reply(body: Value) -> (u16, &'static str, String) {
    (200, "application/json", body.to_string())
}

fn searxng_results(count: usize) -> Value {
    let results: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "title": format!("SearX result {i}"),
                "url": format!("https://www{i}.example.org/page/{i}"),
                "content": format!("snippet {i}"),
                "publishedDate": if i == 0 { json!("2024-05-01T10:00:00") } else { Value::Null },
            })
        })
        .collect();
    json!({"query": "q", "results": results})
}

fn tavily_results(count: usize) -> Value {
    let results: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "title": format!("Tavily result {i}"),
                "url": format!("https://tavily{i}.example.net/{i}"),
                "content": format!("tavily snippet {i}"),
                "published_date": "2023-02-03",
            })
        })
        .collect();
    json!({"query": "q", "results": results})
}

/// A Falcon root with `section` as its `[websearch]` table.
fn root(section: &str) -> TempDir {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!("database = 'falcon.db'\nagents_dir = 'agents'\n\n[websearch]\n{section}"),
    )
    .unwrap();
    root
}

/// The Falcon MCP server spoken to over stdio.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: i64,
}

impl Server {
    fn start(root: &Path, tavily_key: Option<&str>) -> Server {
        let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
        command
            .args(["__mcp", "--root"])
            .arg(root)
            .args(["--agent", "tester"])
            .env_remove(KEY_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(key) = tavily_key {
            command.env(KEY_ENV, key);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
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
        server.request(
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}),
        );
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(30))
                .expect("no message from the MCP server");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }

    fn tool_names(&mut self) -> Vec<String> {
        let reply = self.request("tools/list", json!({}));
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }

    fn search(&mut self, query: &str) -> Value {
        self.call("web_search", json!({"query": query}))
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

fn is_error(reply: &Value) -> bool {
    reply["result"]["isError"] == true
}

#[test]
fn searxng_results_are_five_short_lines() {
    let mut results = searxng_results(8);
    results["results"][1]["content"] = json!(format!("{}\nend", "x".repeat(400)));
    results["results"][2]["title"] = json!("Pipe | in\ntitle");
    let (url, seen) = serve(vec![json_reply(results)]);
    let root = root(&format!("searxng_url = '{url}'\n"));
    let mut server = Server::start(root.path(), None);

    let reply = server.search("rust language");
    assert!(!is_error(&reply), "{reply}");
    let output = text(&reply);
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), 5, "{output}");
    assert_eq!(
        lines[0],
        "SearX result 0 | www0.example.org | 2024-05-01 | https://www0.example.org/page/0 | snippet 0"
    );
    assert_eq!(
        lines[3],
        "SearX result 3 | www3.example.org |  | https://www3.example.org/page/3 | snippet 3"
    );
    let snippet = lines[1].rsplit(" | ").next().unwrap();
    assert_eq!(snippet.chars().count(), 300, "{snippet}");
    assert!(
        snippet.starts_with("xxx") && snippet.ends_with('…'),
        "{snippet}"
    );
    assert!(
        lines[2].starts_with("Pipe / in title | www2.example.org"),
        "{}",
        lines[2]
    );

    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    let first_line = request.head.lines().next().unwrap();
    assert!(first_line.starts_with("GET /search?"), "{first_line}");
    assert!(first_line.contains("q=rust+language") || first_line.contains("q=rust%20language"));
    assert!(first_line.contains("format=json"), "{first_line}");
}

#[test]
fn web_search_is_listed_and_web_open_is_hidden_until_opened() {
    let root = root("");
    let mut server = Server::start(root.path(), None);
    let names = server.tool_names();
    assert!(names.contains(&"web_search".to_owned()), "{names:?}");
    assert!(!names.contains(&"web_open".to_owned()), "{names:?}");
    let reply = server.call("web_open", json!({"url": "http://127.0.0.1:1/"}));
    assert!(reply["error"].is_object(), "{reply}");

    let opened = server.call("tools_open", json!({"name": "web_open"}));
    assert!(!is_error(&opened), "{opened}");
    assert!(server.tool_names().contains(&"web_open".to_owned()));
}

#[test]
fn tavily_is_the_fallback_when_searxng_fails() {
    let (searx, _) = serve(vec![(500, "text/plain", "boom".into())]);
    let (tavily, seen) = serve(vec![json_reply(tavily_results(7))]);
    let root = root(&format!(
        "searxng_url = '{searx}'\ntavily_url = '{tavily}/search'\ntavily_api_key_env = '{KEY_ENV}'\n"
    ));
    let mut server = Server::start(root.path(), Some("fake-test-key"));

    let reply = server.search("rust");
    assert!(!is_error(&reply), "{reply}");
    let output = text(&reply);
    assert_eq!(output.lines().count(), 5, "{output}");
    assert_eq!(
        output.lines().next().unwrap(),
        "Tavily result 0 | tavily0.example.net | 2023-02-03 | https://tavily0.example.net/0 | tavily snippet 0"
    );
    assert!(!output.contains("SearX"), "{output}");

    let request = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        request.head.starts_with("POST /search "),
        "{}",
        request.head
    );
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer fake-test-key"),
        "{}",
        request.head
    );
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body, json!({"query": "rust", "max_results": 5}));
}

#[test]
fn unreachable_or_empty_searxng_falls_back_to_tavily() {
    let (tavily, _) = serve(vec![
        json_reply(tavily_results(2)),
        json_reply(tavily_results(1)),
    ]);
    let config = |searx: &str| {
        format!(
            "searxng_url = '{searx}'\ntavily_url = '{tavily}/search'\ntavily_api_key_env = '{KEY_ENV}'\n"
        )
    };

    let root_dead = root(&config(&dead_url()));
    let mut server = Server::start(root_dead.path(), Some("k"));
    let reply = server.search("rust");
    assert!(!is_error(&reply), "{reply}");
    assert_eq!(text(&reply).lines().count(), 2);

    let (empty, _) = serve(vec![json_reply(searxng_results(0))]);
    let root_empty = root(&config(&empty));
    let mut server = Server::start(root_empty.path(), Some("k"));
    let reply = server.search("rust");
    assert!(!is_error(&reply), "{reply}");
    assert!(text(&reply).starts_with("Tavily result 0"), "{reply}");
}

#[test]
fn provider_tavily_is_primary_and_searxng_its_fallback() {
    let (searx, searx_seen) = serve(vec![json_reply(searxng_results(3))]);
    let (tavily, _) = serve(vec![json_reply(tavily_results(3))]);
    let root_ok = root(&format!(
        "provider = 'tavily'\nsearxng_url = '{searx}'\ntavily_url = '{tavily}'\ntavily_api_key_env = '{KEY_ENV}'\n"
    ));
    let mut server = Server::start(root_ok.path(), Some("k"));
    let reply = server.search("rust");
    assert!(text(&reply).starts_with("Tavily result 0"), "{reply}");
    assert!(
        searx_seen.recv_timeout(Duration::from_millis(200)).is_err(),
        "SearXNG must not be asked when Tavily answers"
    );

    let (tavily_bad, _) = serve(vec![(200, "application/json", "not json".into())]);
    let root_bad = root(&format!(
        "provider = 'tavily'\nsearxng_url = '{searx}'\ntavily_url = '{tavily_bad}'\ntavily_api_key_env = '{KEY_ENV}'\n"
    ));
    let mut server = Server::start(root_bad.path(), Some("k"));
    let reply = server.search("rust");
    assert!(!is_error(&reply), "{reply}");
    assert!(text(&reply).starts_with("SearX result 0"), "{reply}");
}

#[test]
fn missing_tavily_key_is_a_readable_error() {
    let (searx, _) = serve(vec![(502, "text/plain", "bad gateway".into())]);
    let root_failing = root(&format!(
        "searxng_url = '{searx}'\ntavily_api_key_env = '{KEY_ENV}'\n"
    ));
    let mut server = Server::start(root_failing.path(), None);
    let reply = server.search("rust");
    assert!(is_error(&reply), "{reply}");
    let message = text(&reply);
    assert!(message.contains("SearXNG"), "{message}");
    assert!(message.contains("502"), "{message}");
    assert!(message.contains(KEY_ENV), "{message}");
    assert!(message.contains("keytwig"), "{message}");

    // Tavily as primary without its key falls back to SearXNG.
    let (searx_ok, _) = serve(vec![json_reply(searxng_results(1))]);
    let root_tavily = root(&format!(
        "provider = 'tavily'\nsearxng_url = '{searx_ok}'\ntavily_api_key_env = '{KEY_ENV}'\n"
    ));
    let mut server = Server::start(root_tavily.path(), None);
    let reply = server.search("rust");
    assert!(!is_error(&reply), "{reply}");
    assert!(text(&reply).starts_with("SearX result 0"), "{reply}");
}

#[test]
fn tavily_url_must_be_loopback_http() {
    let root = root(&format!(
        "provider = 'tavily'\nsearxng_url = '{}'\ntavily_url = 'http://example.com/search'\n",
        dead_url()
    ));
    let mut server = Server::start(root.path(), Some("k"));
    let reply = server.search("rust");
    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("tavily_url"), "{reply}");
}

#[test]
fn unknown_websearch_keys_are_refused() {
    let root = root("provder = 'tavily'\n");
    let mut server = Server::start(root.path(), None);
    let reply = server.search("rust");
    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("provder"), "{reply}");
}

fn article(paragraphs: usize) -> String {
    let body: String = (0..paragraphs)
        .map(|i| {
            format!(
                "<p>Paragraph {i} of the falcon article explains how the control plane keeps state in SQLite, \
                 reads its configuration from TOML and supervises worker processes with care.</p>\n"
            )
        })
        .collect();
    format!(
        "<!doctype html><html><head><title>Falcon notes</title><script>var tracker = 1;</script></head>\
         <body><nav><a href='/'>Home</a> <a href='/about'>About</a></nav>\
         <article><h1>Falcon notes</h1>{body}</article>\
         <footer>Copyright footer text</footer></body></html>"
    )
}

fn open_page(root: &Path, url: &str) -> Value {
    let mut server = Server::start(root, None);
    server.call("tools_open", json!({"name": "web_open"}));
    server.call("web_open", json!({"url": url}))
}

#[test]
fn web_open_extracts_the_article() {
    let (url, _) = serve(vec![(200, "text/html; charset=utf-8", article(6))]);
    let root = root(LOCAL);
    let reply = open_page(root.path(), &format!("{url}/post"));
    assert!(!is_error(&reply), "{reply}");
    let output = text(&reply);
    assert!(output.starts_with("Title: Falcon notes\n"), "{output}");
    assert!(output.contains(&format!("URL: {url}/post\n")), "{output}");
    assert!(
        output.contains("Paragraph 0 of the falcon article"),
        "{output}"
    );
    assert!(
        output.contains("Paragraph 5 of the falcon article"),
        "{output}"
    );
    assert!(!output.contains("tracker"), "{output}");
    assert!(!output.contains("Copyright footer"), "{output}");
}

#[test]
fn web_open_stays_within_4000_tokens() {
    let (url, _) = serve(vec![(200, "text/html", article(400))]);
    let root = root(LOCAL);
    let reply = open_page(root.path(), &url);
    assert!(!is_error(&reply), "{reply}");
    let output = text(&reply);
    assert!(output.len() <= 16_000, "{} bytes", output.len());
    assert!(output.len() > 14_000, "{} bytes", output.len());
    assert!(
        output.ends_with("[truncated]"),
        "{}",
        &output[output.len() - 200..]
    );
    assert!(output.contains("Paragraph 0 of"), "{output}");
}

#[test]
fn web_open_falls_back_to_page_text() {
    let page =
        "<html><head><style>p { color: red }</style></head><body><p>Short note.</p></body></html>";
    let (url, _) = serve(vec![(200, "text/html", page.into())]);
    let root = root(LOCAL);
    let reply = open_page(root.path(), &url);
    assert!(!is_error(&reply), "{reply}");
    let output = text(&reply);
    assert!(output.contains("Short note."), "{output}");
    assert!(!output.contains("color"), "{output}");
}

#[test]
fn web_open_errors_are_readable() {
    let root = root(LOCAL);
    let reply = open_page(root.path(), "file:///etc/passwd");
    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("http"), "{reply}");

    let (url, _) = serve(vec![(404, "text/html", "<p>gone</p>".into())]);
    let with_credentials = url.replace("http://", "http://user:secret@");
    let reply = open_page(root.path(), &format!("{with_credentials}/missing"));
    assert!(is_error(&reply), "{reply}");
    let message = text(&reply);
    assert!(message.contains("404"), "{message}");
    assert!(!message.contains("secret"), "{message}");

    let reply = open_page(root.path(), &format!("{}/x", dead_url()));
    assert!(is_error(&reply), "{reply}");

    let (pdf, _) = serve(vec![(200, "application/pdf", "%PDF-1.7".into())]);
    let reply = open_page(root.path(), &pdf);
    assert!(is_error(&reply), "{reply}");
    assert!(text(&reply).contains("application/pdf"), "{reply}");
}

/// Filter of `web_open`: by default it refuses the loopback page in every
/// spelling and never connects; `web_open_allow_private = true` opens it.
#[test]
fn web_open_refuses_internal_addresses_unless_allowed() {
    let (url, seen) = serve(vec![(
        200,
        "text/html",
        "<p>INTERNAL-ONLY-DATA token=abc</p>".into(),
    )]);
    let port = url.rsplit(':').next().unwrap().to_owned();
    let refused = root("");
    for target in [
        format!("{url}/"),
        format!("http://localhost:{port}/"),
        format!("http://2130706433:{port}/"),
        format!("http://0x7f.1:{port}/"),
        format!("http://[::1]:{port}/"),
        format!("http://[::ffff:127.0.0.1]:{port}/"),
        "http://10.0.0.1/".into(),
        "http://192.168.1.1/".into(),
        "http://169.254.169.254/latest/meta-data/".into(),
        "http://[fe80::1]/".into(),
        "http://[fd00::1]/".into(),
        "http://0.0.0.0/".into(),
    ] {
        let reply = open_page(refused.path(), &target);
        assert!(is_error(&reply), "{target}: {reply}");
        let message = text(&reply);
        assert!(
            message.contains("refused") && message.contains("web_open_allow_private"),
            "{target}: {message}"
        );
        assert!(!message.contains("INTERNAL-ONLY-DATA"), "{message}");
    }
    assert!(
        seen.recv_timeout(Duration::from_millis(200)).is_err(),
        "a refused page is never requested"
    );

    let allowed = root(LOCAL);
    let reply = open_page(allowed.path(), &format!("{url}/"));
    assert!(!is_error(&reply), "{reply}");
    assert!(text(&reply).contains("INTERNAL-ONLY-DATA"), "{reply}");
}

/// The filter is about `web_open` only: a local SearXNG, the configured search
/// backend, stays reachable with the default setting.
#[test]
fn web_search_reaches_a_local_searxng_with_the_filter_on() {
    let (url, _) = serve(vec![json_reply(searxng_results(1))]);
    let root = root(&format!("searxng_url = '{url}'\n"));
    let mut server = Server::start(root.path(), None);
    let reply = server.search("falcon");
    assert!(!is_error(&reply), "{reply}");
    assert!(text(&reply).contains("SearX result 0"), "{reply}");
}
