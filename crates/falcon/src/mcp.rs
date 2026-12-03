//! Falcon's own MCP server, started by the worker CLI as `falcon __mcp`.
//!
//! A hand-rolled JSON-RPC 2.0 server over stdio (one message per line). A session
//! opens with few tools; extra tools stay hidden until the model asks for them
//! through `tools_open`. Results larger than the output cap are saved to a file.

use std::{
    error::Error,
    fs,
    io::{self, BufRead, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Protocol versions this server speaks; the newest one is offered by default.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Default output cap, in estimated tokens.
const DEFAULT_OUTPUT_CAP_TOKENS: usize = 8_000;
/// Token estimate: one token per four bytes of UTF-8 text, rounded up.
const BYTES_PER_TOKEN: usize = 4;
/// Bytes of a capped result returned inline before the file path.
const EXCERPT_BYTES: usize = 1_500;
/// Longest skill description kept in the skill index, in characters.
const INDEX_LINE_CHARS: usize = 80;
/// Folder, under the Falcon root, where capped results are saved.
pub(crate) const OUTPUT_DIR: &str = "mcp-output";

#[derive(Deserialize)]
struct Config {
    skills_dir: Option<PathBuf>,
    mcp_output_cap_tokens: Option<usize>,
}

/// What a tool call sees.
struct Context {
    skills: Option<PathBuf>,
}

/// A tool result: text for the model, or an error message shown as a tool error.
type Outcome = std::result::Result<String, String>;

/// One tool of the server. Add a tool by adding an entry to [`TOOLS`]; with
/// `extra: true` it stays hidden until the model opens it with `tools_open`.
struct Tool {
    name: &'static str,
    /// One line shown by `tools_open` for extra tools.
    summary: &'static str,
    description: fn(&Context) -> String,
    schema: fn() -> Value,
    call: fn(&Context, &Value) -> Outcome,
    extra: bool,
}

const TOOLS_OPEN: &str = "tools_open";

const TOOLS: &[Tool] = &[
    Tool {
        name: "skill_load",
        summary: "",
        description: skill_index,
        schema: || string_args(&["name"]),
        call: skill_load,
        extra: false,
    },
    Tool {
        name: "skill_file",
        summary: "read another file of a skill",
        description: |_| "Read a file inside a skill folder, e.g. one its SKILL.md links.".into(),
        schema: || string_args(&["skill", "file"]),
        call: skill_file,
        extra: true,
    },
];

fn string_args(names: &[&str]) -> Value {
    let properties: serde_json::Map<String, Value> = names
        .iter()
        .map(|name| ((*name).to_owned(), json!({"type":"string"})))
        .collect();
    json!({"type":"object","properties":properties,"required":names})
}

/// Runs the server for `--root <dir> --agent <name>` until stdin closes.
pub(crate) fn run(args: &[String]) -> Result<()> {
    let (root, agent) = match args {
        [r, root, a, agent] if r == "--root" && a == "--agent" => (Path::new(root), agent),
        _ => return Err("usage: falcon __mcp --root <dir> --agent <name>".into()),
    };
    crate::core::single_component(agent)?;
    let root = root.canonicalize()?;
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    let mut server = Server {
        context: Context {
            skills: config.skills_dir.map(|dir| resolve(&root, &dir)),
        },
        output: Output {
            dir: root.join(OUTPUT_DIR),
            agent: agent.clone(),
            cap_bytes: config
                .mcp_output_cap_tokens
                .unwrap_or(DEFAULT_OUTPUT_CAP_TOKENS)
                .saturating_mul(BYTES_PER_TOKEN),
        },
        opened: Vec::new(),
    };
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    for line in stdin.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let replies = match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.handle(&message),
            Err(_) => vec![error_reply(Value::Null, -32700, "parse error")],
        };
        for reply in replies {
            writeln!(stdout, "{reply}")?;
        }
        stdout.flush()?;
    }
    Ok(())
}

/// `~` and `~/x` expand to the home folder; relative paths start at the Falcon root.
fn resolve(root: &Path, dir: &Path) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    if dir == Path::new("~") {
        if let Some(home) = home() {
            return home;
        }
    } else if let (Ok(rest), Some(home)) = (dir.strip_prefix("~"), home()) {
        return home.join(rest);
    }
    root.join(dir)
}

struct Server {
    context: Context,
    output: Output,
    opened: Vec<&'static str>,
}

impl Server {
    /// Replies to one message: nothing for notifications, else one reply, plus
    /// `notifications/tools/list_changed` after a successful `tools_open`.
    fn handle(&mut self, message: &Value) -> Vec<Value> {
        let Some(id) = message.get("id").cloned() else {
            return Vec::new();
        };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOL_VERSIONS
                    .iter()
                    .find(|v| **v == asked)
                    .unwrap_or(&PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "falcon", "version": env!("CARGO_PKG_VERSION")},
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": self.visible()}),
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let arguments = &params["arguments"];
                if name == TOOLS_OPEN {
                    let outcome = self.open(arguments);
                    let opened = outcome.is_ok();
                    let mut replies = vec![reply(id, tool_result(outcome))];
                    if opened {
                        replies.push(
                            json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                        );
                    }
                    return replies;
                }
                match TOOLS
                    .iter()
                    .find(|t| t.name == name && (!t.extra || self.opened.contains(&t.name)))
                {
                    Some(tool) => {
                        let outcome = (tool.call)(&self.context, arguments)
                            .and_then(|text| self.output.cap(tool.name, text));
                        tool_result(outcome)
                    }
                    None => return vec![error_reply(id, -32602, &format!("unknown tool: {name}"))],
                }
            }
            _ => return vec![error_reply(id, -32601, "method not found")],
        };
        vec![reply(id, result)]
    }

    fn hidden(&self) -> Vec<&'static Tool> {
        TOOLS
            .iter()
            .filter(|t| t.extra && !self.opened.contains(&t.name))
            .collect()
    }

    fn visible(&self) -> Vec<Value> {
        let describe = |name: &str, description: String, schema: Value| json!({"name": name, "description": description, "inputSchema": schema});
        let mut tools: Vec<Value> = TOOLS
            .iter()
            .filter(|t| !t.extra)
            .map(|t| describe(t.name, (t.description)(&self.context), (t.schema)()))
            .collect();
        let hidden = self.hidden();
        if !hidden.is_empty() {
            let list: Vec<String> = hidden
                .iter()
                .map(|t| format!("{} ({})", t.name, t.summary))
                .collect();
            tools.push(describe(
                TOOLS_OPEN,
                format!("Reveal an extra tool by name: {}.", list.join(", ")),
                string_args(&["name"]),
            ));
        }
        tools.extend(
            TOOLS
                .iter()
                .filter(|t| self.opened.contains(&t.name))
                .map(|t| describe(t.name, (t.description)(&self.context), (t.schema)())),
        );
        tools
    }

    fn open(&mut self, arguments: &Value) -> Outcome {
        let name = argument(arguments, "name")?;
        let tool = self
            .hidden()
            .into_iter()
            .find(|t| t.name == name)
            .ok_or_else(|| format!("no hidden tool named {name}"))?;
        self.opened.push(tool.name);
        Ok(format!("{} is now available.", tool.name))
    }
}

fn reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn tool_result(outcome: Outcome) -> Value {
    let (text, is_error) = match outcome {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    json!({"content":[{"type":"text","text":text}],"isError":is_error})
}

fn argument<'a>(arguments: &'a Value, name: &str) -> std::result::Result<&'a str, String> {
    arguments[name]
        .as_str()
        .ok_or_else(|| format!("missing string argument: {name}"))
}

/// Where capped results go and how large an inline result may be.
struct Output {
    dir: PathBuf,
    agent: String,
    cap_bytes: usize,
}

impl Output {
    /// Returns `text` unchanged when it fits the cap; otherwise saves it to a file
    /// and returns an excerpt with the file path and size.
    fn cap(&self, tool: &str, text: String) -> Outcome {
        if text.len() <= self.cap_bytes {
            return Ok(text);
        }
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let path = self.dir.join(format!(
            "{}-{tool}-{millis}-{}-{}.txt",
            self.agent,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&self.dir)
            .and_then(|()| fs::write(&path, &text))
            .map_err(|e| format!("output over the cap and not saved: {e}"))?;
        let mut end = EXCERPT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(format!(
            "{}\n[...]\nOutput too long for the context: {} bytes, about {} tokens.\nFull output saved to: {}",
            &text[..end],
            text.len(),
            text.len().div_ceil(BYTES_PER_TOKEN),
            path.display()
        ))
    }
}

/// A path inside `base` made of plain components, existing and not escaping
/// `base` through symlinks.
fn inside(base: &Path, relative: &str) -> std::result::Result<PathBuf, String> {
    let rejected = || format!("not a path inside the skills folder: {relative}");
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(rejected());
    }
    let base = base.canonicalize().map_err(|e| e.to_string())?;
    let path = base.join(relative).canonicalize().map_err(|_| rejected())?;
    if path.starts_with(&base) && path != base {
        Ok(path)
    } else {
        Err(rejected())
    }
}

fn skills_dir(context: &Context) -> std::result::Result<&Path, String> {
    context
        .skills
        .as_deref()
        .ok_or_else(|| "skills_dir is not set in falcon.toml".to_owned())
}

fn skill_load(context: &Context, arguments: &Value) -> Outcome {
    let name = argument(arguments, "name")?;
    let skill = inside(skills_dir(context)?, name)?;
    fs::read_to_string(skill.join("SKILL.md")).map_err(|_| format!("no skill named {name}"))
}

fn skill_file(context: &Context, arguments: &Value) -> Outcome {
    let skill = argument(arguments, "skill")?;
    let file = argument(arguments, "file")?;
    let skill = inside(skills_dir(context)?, skill)?;
    let path = inside(&skill, file)?;
    fs::read_to_string(&path).map_err(|e| format!("cannot read {file}: {e}"))
}

/// The `skill_load` description: one line per top-level skill, so the model sees
/// the first layer only; nested skills are listed by their group's SKILL.md.
fn skill_index(context: &Context) -> String {
    let mut lines = Vec::new();
    if let Some(dir) = context.skills.as_deref()
        && let Ok(entries) = fs::read_dir(dir)
    {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            let Ok(skill) = inside(dir, &name) else {
                continue;
            };
            let Ok(text) = fs::read_to_string(skill.join("SKILL.md")) else {
                continue;
            };
            lines.push(format!("- {name}: {}", short(&description(&text))));
        }
    }
    let mut text = String::from("Load a skill's instructions by name (nested skills: group/name).");
    if !lines.is_empty() {
        text.push_str(" Skills:\n");
        text.push_str(&lines.join("\n"));
    }
    text
}

/// The `description` of a SKILL.md front matter, on one line.
fn description(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return String::new();
    }
    let mut found: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        match &mut found {
            None => {
                if let Some(value) = line.strip_prefix("description:") {
                    let value = value.trim();
                    let block = matches!(value.chars().next(), Some('>' | '|'));
                    found = Some(if block {
                        String::new()
                    } else {
                        value.to_owned()
                    });
                }
            }
            Some(value) if line.starts_with([' ', '\t']) => {
                value.push(' ');
                value.push_str(line.trim());
            }
            Some(_) => break,
        }
    }
    let value = found.unwrap_or_default();
    let value = value.trim();
    let unquoted = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value);
    unquoted.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn short(line: &str) -> String {
    if line.chars().count() <= INDEX_LINE_CHARS {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(INDEX_LINE_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}
