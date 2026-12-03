//! Web search tools of the MCP server: `web_search` asks SearXNG (or Tavily)
//! and falls back to the other provider; `web_open` fetches one page on
//! request and extracts its text locally with readabilityrs.

use crate::mcp::{Context, Outcome, Tool};
use reqwest::{
    Url,
    blocking::{Client, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{fmt, fs, io::Read, time::Duration};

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
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            provider: Provider::default(),
            searxng_url: default_searxng_url(),
            tavily_api_key_env: default_tavily_key_env(),
            tavily_url: None,
        }
    }
}

fn default_searxng_url() -> String {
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
    let response = response.map_err(|e| e.without_url().to_string())?;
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

fn web_open(_context: &Context, arguments: &Value) -> Outcome {
    let raw = arguments["url"]
        .as_str()
        .ok_or("missing string argument: url")?;
    let asked = Url::parse(raw.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or("url must be an absolute http or https URL")?;
    let client = client(PAGE_TIMEOUT)?;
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
