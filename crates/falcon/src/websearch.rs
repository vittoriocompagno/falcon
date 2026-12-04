//! Web search tools of the MCP server: `web_search` asks SearXNG (or Tavily)
//! and falls back to the other provider; `web_open` fetches one page on
//! request and extracts its text locally with readabilityrs.
//!
//! `web_open` refuses loopback, private, link-local and other non-public
//! addresses unless `web_open_allow_private = true`: the URL's host, every
//! redirect target and every address a name resolves to are checked, and the
//! connection only uses addresses that passed. `web_search` talks to the
//! configured providers, so a local SearXNG stays reachable.

use crate::mcp::{Context, Outcome, Tool};
use reqwest::{
    Url,
    blocking::{Client, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    error::Error,
    fmt, fs,
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};

/// Results returned by `web_search`.
const MAX_RESULTS: usize = 5;
/// Characters kept of a result snippet.
const SNIPPET_CHARS: usize = 300;
/// Characters kept of a result title.
const TITLE_CHARS: usize = 150;
/// Token budget of an opened page, estimated like the MCP output cap.
const PAGE_TOKENS: usize = 4_000;
const BYTES_PER_TOKEN: usize = 4;
/// Largest search response read.
const MAX_SEARCH_BYTES: u64 = 1024 * 1024;
/// Largest page body read; the rest is ignored.
const MAX_PAGE_BYTES: u64 = 2 * 1024 * 1024;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
const PAGE_TIMEOUT: Duration = Duration::from_secs(20);
const TRUNCATED: &str = "\n[truncated]";
/// Redirects `web_open` follows, as reqwest's default policy does.
const MAX_REDIRECTS: usize = 10;

const TOOLS: &[Tool] = &[
    Tool {
        name: "web_search",
        summary: "",
        description: |_| {
            "Search the web. Returns up to 5 lines: title | host | date | URL | snippet.".into()
        },
        schema: || json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
        call: web_search,
        extra: false,
    },
    Tool {
        name: "web_open",
        summary: "read a web page as text",
        description: |_| {
            "Open an http(s) page and return its main text, at most 4000 tokens.".into()
        },
        schema: || json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}),
        call: web_open,
        extra: true,
    },
];

pub(crate) fn tools() -> &'static [Tool] {
    TOOLS
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    websearch: Settings,
}

/// The `[websearch]` table of `falcon.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    provider: Provider,
    #[serde(default = "default_searxng_url")]
    searxng_url: String,
    /// Environment variable holding the Tavily key, injected by keytwig.
    #[serde(default = "default_tavily_key_env")]
    tavily_api_key_env: String,
    /// Test override of the Tavily endpoint; loopback HTTP only.
    tavily_url: Option<String>,
    /// Lets `web_open` read loopback, private and link-local addresses.
    #[serde(default)]
    web_open_allow_private: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            provider: Provider::default(),
            searxng_url: default_searxng_url(),
            tavily_api_key_env: default_tavily_key_env(),
            tavily_url: None,
            web_open_allow_private: false,
        }
    }
}

pub(crate) fn default_searxng_url() -> String {
    "http://127.0.0.1:8888".into()
}

fn default_tavily_key_env() -> String {
    "FALCON_TAVILY_API_KEY".into()
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Provider {
    #[default]
    Searxng,
    Tavily,
}

impl Provider {
    fn other(self) -> Provider {
        match self {
            Provider::Searxng => Provider::Tavily,
            Provider::Tavily => Provider::Searxng,
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Provider::Searxng => "SearXNG",
            Provider::Tavily => "Tavily",
        })
    }
}

fn settings(context: &Context) -> Result<Settings, String> {
    let text = fs::read_to_string(context.root.join("falcon.toml"))
        .map_err(|e| format!("cannot read falcon.toml: {e}"))?;
    let file: File =
        toml::from_str(&text).map_err(|e| format!("invalid [websearch] config: {e}"))?;
    Ok(file.websearch)
}

/// One search hit, already reduced to the fields shown.
struct Hit {
    title: String,
    url: String,
    date: String,
    snippet: String,
}

fn web_search(context: &Context, arguments: &Value) -> Outcome {
    let query = arguments["query"]
        .as_str()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or("missing string argument: query")?;
    let settings = settings(context)?;
    let client = client(SEARCH_TIMEOUT)?;
    let primary = settings.provider;
    let first = search(&client, &settings, primary, query);
    let hits = match first {
        Ok(hits) => hits,
        Err(first_error) => {
            let fallback = primary.other();
            match search(&client, &settings, fallback, query) {
                Ok(hits) => {
                    eprintln!("falcon web_search: {first_error}; used {fallback} instead");
                    hits
                }
                Err(second_error) => return Err(format!("{first_error}; {second_error}")),
            }
        }
    };
    Ok(hits.iter().map(line).collect::<Vec<_>>().join("\n"))
}

/// Asks one provider; any failure, including no results, is an error naming it.
fn search(
    client: &Client,
    settings: &Settings,
    provider: Provider,
    query: &str,
) -> Result<Vec<Hit>, String> {
    let fail = |message: String| format!("{provider} failed: {message}");
    let (response, date_field) = match provider {
        Provider::Searxng => {
            let base = settings.searxng_url.trim_end_matches('/');
            let url = Url::parse(&format!("{base}/search"))
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .ok_or_else(|| fail("searxng_url must be an http(s) URL".into()))?;
            let response = client
                .get(url)
                .query(&[("q", query), ("format", "json")])
                .send();
            (response, "publishedDate")
        }
        Provider::Tavily => {
            let url = tavily_url(settings).map_err(&fail)?;
            let name = &settings.tavily_api_key_env;
            let key = std::env::var(name)
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| {
                    format!(
                        "Tavily is not available: {name} is not set (inject the key with keytwig)"
                    )
                })?;
            let response = client
                .post(url)
                .bearer_auth(key)
                .json(&json!({"query": query, "max_results": MAX_RESULTS}))
                .send();
            (response, "published_date")
        }
    };
    let body = read_ok(response, MAX_SEARCH_BYTES).map_err(&fail)?;
    let value: Value =
        serde_json::from_slice(&body).map_err(|e| fail(format!("invalid JSON: {e}")))?;
    let hits: Vec<Hit> = value["results"]
        .as_array()
        .ok_or_else(|| fail("no results array".into()))?
        .iter()
        .filter_map(|result| hit(result, date_field))
        .take(MAX_RESULTS)
        .collect();
    if hits.is_empty() {
        return Err(fail("no results".into()));
    }
    Ok(hits)
}

/// The Tavily endpoint: the public API, or a loopback HTTP override.
fn tavily_url(settings: &Settings) -> Result<Url, String> {
    let Some(raw) = &settings.tavily_url else {
        return Url::parse("https://api.tavily.com/search").map_err(|e| e.to_string());
    };
    Url::parse(raw)
        .ok()
        .filter(|u| {
            u.scheme() == "http"
                && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        })
        .ok_or_else(|| "tavily_url must be a loopback http URL".into())
}

fn hit(result: &Value, date_field: &str) -> Option<Hit> {
    let url = result["url"].as_str()?.trim();
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let field = |name: &str| result[name].as_str().map(clean).unwrap_or_default();
    let date = field(date_field);
    let date = match date.get(..10) {
        Some(day) if is_iso_day(day) => day.to_owned(),
        _ => date,
    };
    Some(Hit {
        title: shorten(&field("title"), TITLE_CHARS),
        url: clean(url),
        date,
        snippet: shorten(&field("content"), SNIPPET_CHARS),
    })
}

fn is_iso_day(day: &str) -> bool {
    day.bytes().enumerate().all(|(i, b)| {
        if i == 4 || i == 7 {
            b == b'-'
        } else {
            b.is_ascii_digit()
        }
    })
}

/// `title | host | date | URL | snippet`.
fn line(hit: &Hit) -> String {
    let host = Url::parse(&hit.url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    format!(
        "{} | {host} | {} | {} | {}",
        hit.title, hit.date, hit.url, hit.snippet
    )
}

/// One line of text without the column separator.
fn clean(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "/")
}

/// At most `chars` characters, the last one an ellipsis when cut.
fn shorten(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(chars - 1).collect();
    cut.push('…');
    cut
}

fn client(timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .timeout(timeout)
        .user_agent(concat!("falcon/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))
}

/// The body of a 2xx response, at most `limit` bytes; errors never carry the URL.
fn read_ok(response: reqwest::Result<Response>, limit: u64) -> Result<Vec<u8>, String> {
    let response = response.map_err(describe)?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let mut body = Vec::new();
    response
        .take(limit)
        .read_to_end(&mut body)
        .map_err(|e| format!("reading the response: {e}"))?;
    Ok(body)
}

/// Whether `web_open` refuses `ip` by default: anything that is not a public
/// unicast address (loopback, private, link-local, shared, unspecified,
/// broadcast, multicast, documentation, benchmarking, reserved), including IPv4
/// addresses carried inside IPv6 (mapped, compatible, NAT64, 6to4).
fn non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => non_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_v4(v6) {
                return non_public_v4(v4);
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (first & 0xffc0) == 0xfec0 // site-local fec0::/10
                || (first == 0x2001 && v6.segments()[1] == 0x0db8) // documentation
        }
    }
}

fn non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64) // shared address space 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b & 0xfe) == 18) // benchmarking 198.18.0.0/15
        || a >= 240 // reserved
}

/// The IPv4 address inside an IPv6 one that carries it, if any.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let low = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    match s {
        // ::ffff:a.b.c.d (mapped) and ::a.b.c.d (compatible, deprecated)
        [0, 0, 0, 0, 0, 0xffff, _, _] => Some(low),
        [0, 0, 0, 0, 0, 0, _, _] if !ip.is_loopback() && !ip.is_unspecified() => Some(low),
        // 64:ff9b::a.b.c.d (NAT64)
        [0x64, 0xff9b, 0, 0, 0, 0, _, _] => Some(low),
        // 2002:aabb:ccdd::/48 (6to4)
        [0x2002, hi, lo, ..] => Some(Ipv4Addr::new(
            (hi >> 8) as u8,
            hi as u8,
            (lo >> 8) as u8,
            lo as u8,
        )),
        _ => None,
    }
}

const PRIVATE_REFUSED: &str = "refused: the address is loopback, private, link-local or otherwise not public (set web_open_allow_private = true in [websearch] to allow it)";

/// Refuses a URL whose host is, or resolves to, a non-public address.
fn check_public(url: &Url) -> Result<(), String> {
    let port = url.port_or_known_default().unwrap_or(80);
    let host = url.host_str().ok_or("the URL has no host")?;
    // The URL parser already turned other IPv4 forms (2130706433, 0x7f.1) into
    // dotted quads; IPv6 literals keep their brackets.
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<IpAddr> = match literal.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {host}: {e}"))?
            .map(|a| a.ip())
            .collect(),
    };
    if addresses.is_empty() || addresses.iter().any(|ip| non_public(*ip)) {
        return Err(PRIVATE_REFUSED.into());
    }
    Ok(())
}

/// Resolver of the `web_open` client: hands reqwest only public addresses, so a
/// name that changes its answer between the check and the connection still
/// cannot reach an internal one.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let all: Vec<SocketAddr> = (host.as_str(), 0).to_socket_addrs()?.collect();
            if all.is_empty() || all.iter().any(|a| non_public(a.ip())) {
                return Err(PRIVATE_REFUSED.into());
            }
            let addrs: reqwest::dns::Addrs = Box::new(all.into_iter());
            Ok(addrs)
        })
    }
}

/// The `web_open` client: with the filter on, every redirect target is checked,
/// names resolve through [`PublicOnly`], and no proxy stands in between.
fn page_client(allow_private: bool) -> Result<Client, String> {
    let builder = Client::builder()
        .timeout(PAGE_TIMEOUT)
        .user_agent(concat!("falcon/", env!("CARGO_PKG_VERSION")));
    let builder = if allow_private {
        builder
    } else {
        builder
            .no_proxy()
            .dns_resolver(Arc::new(PublicOnly))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                match check_public(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(message) => attempt.error(message),
                }
            }))
    };
    builder.build().map_err(|e| format!("HTTP client: {e}"))
}

/// A request error and its causes, without the URL.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        let text = inner.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        cause = inner.source();
    }
    message
}

fn web_open(context: &Context, arguments: &Value) -> Outcome {
    let raw = arguments["url"]
        .as_str()
        .ok_or("missing string argument: url")?;
    let asked = Url::parse(raw.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or("url must be an absolute http or https URL")?;
    let allow_private = settings(context)?.web_open_allow_private;
    if !allow_private {
        check_public(&asked).map_err(|e| {
            let mut url = asked.clone();
            let _ = url.set_username("");
            let _ = url.set_password(None);
            format!("cannot open {url}: {e}")
        })?;
    }
    let client = page_client(allow_private)?;
    let response = client.get(asked.clone()).send();
    // The page actually read, after redirects, never with its credentials.
    let mut url = response.as_ref().map_or(asked, |r| r.url().clone());
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let content_type = response
        .as_ref()
        .ok()
        .and_then(|r| r.headers().get(reqwest::header::CONTENT_TYPE))
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase);
    let html = content_type.as_deref().is_none_or(|t| t.contains("html"));
    if !html
        && content_type
            .as_deref()
            .is_some_and(|t| !(t.starts_with("text/") || t.contains("json") || t.contains("xml")))
    {
        return Err(format!(
            "cannot open {url}: unsupported content type {}",
            content_type.unwrap_or_default()
        ));
    }
    let body = read_ok(response, MAX_PAGE_BYTES).map_err(|e| format!("cannot open {url}: {e}"))?;
    let body = String::from_utf8_lossy(&body);
    let (title, text) = if html {
        extract(&body, url.as_str())
    } else {
        (None, body.into_owned())
    };
    let mut page = format!(
        "Title: {}\nURL: {url}\n\n",
        title.as_deref().map(clean).unwrap_or_default()
    );
    page.push_str(&tidy(&text));
    Ok(fit(page, PAGE_TOKENS * BYTES_PER_TOKEN))
}

/// Title and main text of an HTML page: the readability article, or the
/// visible text of the whole page when no article is found.
fn extract(html: &str, url: &str) -> (Option<String>, String) {
    let article = readabilityrs::Readability::new(html, Some(url), None)
        .ok()
        .and_then(|r| r.parse());
    if let Some(article) = article
        && let Some(text) = article.text_content.filter(|t| !t.trim().is_empty())
    {
        return (article.title, text);
    }
    let document = scraper::Html::parse_document(html);
    let title = scraper::Selector::parse("title").ok().and_then(|s| {
        document
            .select(&s)
            .next()
            .map(|t| t.text().collect::<String>())
    });
    let hidden = ["head", "script", "style", "noscript", "template"];
    let text = document
        .root_element()
        .descendants()
        .filter_map(|node| {
            let text = node.value().as_text()?;
            let shown = !node.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| hidden.contains(&e.name()))
            });
            shown.then(|| text.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n");
    (title, text)
}

/// Collapses spaces inside lines and runs of blank lines.
fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank { "\n\n" } else { "\n" });
        }
        out.push_str(&line);
        blank = false;
    }
    out
}

/// `text` within `max_bytes`, cut at a line or word end and marked as truncated.
fn fit(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes - TRUNCATED.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    let end = head
        .rfind('\n')
        .filter(|i| *i > end / 2)
        .or_else(|| head.rfind(' '))
        .unwrap_or(end);
    format!("{}{TRUNCATED}", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write as _, net::TcpListener, sync::mpsc, thread};

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn internal_addresses_are_not_public() {
        for text in [
            "127.0.0.1",
            "127.255.0.9",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd12:3456::1",
            "fec0::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(non_public(ip(text)), "{text}");
        }
        for text in ["8.8.8.8", "1.1.1.1", "2606:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!non_public(ip(text)), "{text}");
        }
    }

    #[test]
    fn other_ipv4_spellings_are_refused() {
        for raw in [
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://[::ffff:7f00:1]/",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(check_public(&url).is_err(), "{raw} -> {url}");
        }
        assert!(check_public(&Url::parse("http://8.8.8.8/").unwrap()).is_ok());
    }

    /// Answers each connection with a redirect to `location`; returns its URL.
    fn redirecting(location: String) -> (String, mpsc::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (sender, hits) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buffer = [0; 4096];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sender.send(());
            }
        });
        (url, hits)
    }

    /// The first hop is reached directly here (the tool itself would refuse it);
    /// the redirect to loopback is then refused by the client and never followed.
    #[test]
    fn redirect_to_loopback_is_refused() {
        let (target, target_hits) = redirecting("http://example.invalid/".into());
        let (first, _) = redirecting(target.clone());
        let error = page_client(false)
            .unwrap()
            .get(&first)
            .send()
            .expect_err("the redirect must be refused");
        assert!(error.is_redirect(), "{error}");
        assert!(describe(error).contains("refused"));
        assert!(
            target_hits
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "the loopback target was contacted"
        );

        // With the filter off the same redirect is followed.
        let error = page_client(true).unwrap().get(&first).send().unwrap_err();
        assert!(target_hits.recv_timeout(Duration::from_secs(5)).is_ok());
        drop(error);
    }

    /// Names resolve through the filter too: `localhost` is never connected.
    #[test]
    fn names_resolving_to_loopback_are_refused_at_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = page_client(false)
            .unwrap()
            .get(format!("http://localhost:{port}/"))
            .send()
            .expect_err("localhost must be refused");
        assert!(describe(error).contains("refused"));
    }
}
