//! Falcon's own MCP server, started by the worker CLI as `falcon __mcp`.
//!
//! A hand-rolled JSON-RPC 2.0 server over stdio (one message per line). A session
//! opens with few tools; extra tools stay hidden until the model asks for them
//! through `tools_open`. Results larger than the output cap are saved to a file.

use std::{
    cell::RefCell,
    error::Error,
    fs,
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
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
/// Maximum JSON-RPC input line size, excluding the newline.
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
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
pub(crate) struct Context {
    /// The Falcon root this server was started for.
    pub(crate) root: PathBuf,
    /// The agent whose session this server serves.
    pub(crate) agent: String,
    /// The task the session works on, when the worker passed `--task`.
    pub(crate) task: Option<i64>,
    /// Where the worker's files are: the sandbox's working directory, else the
    /// root. Tools that read the worker's files resolve paths here.
    #[cfg_attr(not(feature = "sites"), allow(dead_code))]
    pub(crate) workdir: PathBuf,
    skills: Option<PathBuf>,
    output_root: PathBuf,
    output_dir: PathBuf,
    cap_bytes: usize,
}

/// A tool result: text for the model, or an error message shown as a tool error.
pub(crate) type Outcome = std::result::Result<String, String>;

/// One tool of the server. Add a tool by adding an entry to [`TOOLS`]; with
/// `extra: true` it stays hidden until the model opens it with `tools_open`.
pub(crate) struct Tool {
    pub(crate) name: &'static str,
    /// One line shown by `tools_open` for extra tools.
    pub(crate) summary: &'static str,
    pub(crate) description: fn(&Context) -> String,
    pub(crate) schema: fn() -> Value,
    pub(crate) call: fn(&Context, &Value) -> Outcome,
    pub(crate) extra: bool,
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
        name: "output_read",
        summary: "read a saved output by id and byte offset",
        description: |_| {
            "Read the next chunk of a saved output. Use the file name as id and the returned next_offset until eof.".into()
        },
        schema: || json!({"type":"object", "properties":{"id":{"type":"string"}, "offset":{"type":"integer", "minimum":0}}, "required":["id","offset"]}),
        call: output_read,
        extra: true,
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

/// Runs the server for `--root <dir> --agent <name> [--task <id>] [--workdir
/// <dir>]` until stdin closes.
pub(crate) fn run(args: &[String]) -> Result<()> {
    const USAGE: &str =
        "usage: falcon __mcp --root <dir> --agent <name> [--task <id>] [--workdir <dir>]";
    let (root, agent, rest) = match args {
        [r, root, a, agent, rest @ ..] if r == "--root" && a == "--agent" => {
            (Path::new(root), agent, rest)
        }
        _ => return Err(USAGE.into()),
    };
    let (mut task, mut workdir) = (None, None);
    for pair in rest.chunks(2) {
        match pair {
            [t, id] if t == "--task" && task.is_none() => {
                task = Some(id.parse::<i64>().map_err(|_| USAGE)?)
            }
            [w, dir] if w == "--workdir" && workdir.is_none() => {
                workdir = Some(Path::new(dir).canonicalize()?)
            }
            _ => return Err(USAGE.into()),
        }
    }
    crate::core::single_component(agent)?;
    let root = root.canonicalize()?;
    let workdir = workdir.unwrap_or_else(|| root.clone());
    let config: Config = toml::from_str(&fs::read_to_string(root.join("falcon.toml"))?)?;
    crate::core::check_output_cap(config.mcp_output_cap_tokens)?;
    let output_root = root.join(OUTPUT_DIR);
    let agent_dir: String = agent
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let output_dir = output_root.join(agent_dir);
    clean_old_outputs(&output_root);
    if fs::symlink_metadata(&output_root).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
        clean_old_outputs(&output_dir);
    }
    let mut server = Server {
        context: Context {
            root: root.to_path_buf(),
            agent: agent.clone(),
            task,
            workdir,
            skills: config.skills_dir.map(|dir| resolve(&root, &dir)),
            output_root: output_root.clone(),
            output_dir: output_dir.clone(),
            cap_bytes: config
                .mcp_output_cap_tokens
                .unwrap_or(DEFAULT_OUTPUT_CAP_TOKENS)
                .saturating_mul(BYTES_PER_TOKEN),
        },
        output: Output {
            dir: output_dir,
            agent: agent.clone(),
            owned: RefCell::new(Vec::new()),
            cap_bytes: config
                .mcp_output_cap_tokens
                .unwrap_or(DEFAULT_OUTPUT_CAP_TOKENS)
                .saturating_mul(BYTES_PER_TOKEN),
        },
        opened: Vec::new(),
    };
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    while let Some((oversized, line)) = read_frame(&mut stdin)? {
        if !oversized && line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let replies = if oversized {
            vec![error_reply(
                Value::Null,
                -32700,
                "input line exceeds 4 MiB limit",
            )]
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(message) => server.handle(&message),
                Err(_) => vec![error_reply(Value::Null, -32700, "parse error")],
            }
        };
        for reply in replies {
            writeln!(stdout, "{reply}")?;
        }
        stdout.flush()?;
    }
    Ok(())
}

/// Consume at most one line, discarding excess bytes until its newline.
fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<(bool, Vec<u8>)>> {
    let mut line = Vec::new();
    let mut oversized = false;
    let mut seen = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(seen.then_some((oversized, line)));
        }
        seen = true;
        let end = buffer.iter().position(|b| *b == b'\n');
        let count = end.unwrap_or(buffer.len());
        if !oversized {
            if line.len().saturating_add(count) > MAX_INPUT_BYTES {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(&buffer[..count]);
            }
        }
        reader.consume(count + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(Some((oversized, line)));
        }
    }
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
                    "instructions": format!(
                        "Falcon MCP server for agent {} (root {}).",
                        self.context.agent,
                        self.context.root.display()
                    ),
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
                match all_tools()
                    .find(|t| t.name == name && (!t.extra || self.opened.contains(&t.name)))
                {
                    Some(tool) => {
                        let outcome = (tool.call)(&self.context, arguments).and_then(|text| {
                            if tool.name == "output_read" {
                                Ok(text)
                            } else {
                                self.output.cap(tool.name, text)
                            }
                        });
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
        all_tools()
            .filter(|t| t.extra && !self.opened.contains(&t.name))
            .collect()
    }

    fn visible(&self) -> Vec<Value> {
        let describe = |name: &str, description: String, schema: Value| json!({"name": name, "description": description, "inputSchema": schema});
        let mut tools: Vec<Value> = all_tools()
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
            all_tools()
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
    owned: RefCell<Vec<PathBuf>>,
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
        let save = || -> io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
                let parent = self
                    .dir
                    .parent()
                    .ok_or_else(|| io::Error::other("output root missing"))?;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(parent)
                    .or_else(|e| {
                        if e.kind() == io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })?;
                if fs::symlink_metadata(parent)?.file_type().is_symlink() {
                    return Err(io::Error::other("output root is a symlink"));
                }
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&self.dir)
                    .or_else(|e| {
                        if e.kind() == io::ErrorKind::AlreadyExists {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })?;
                if fs::symlink_metadata(&self.dir)?.file_type().is_symlink() {
                    return Err(io::Error::other("output directory is a symlink"));
                }
                fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                self.owned.borrow_mut().push(path.clone());
                file.write_all(text.as_bytes())?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(&self.dir)?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                self.owned.borrow_mut().push(path.clone());
                file.write_all(text.as_bytes())?;
            }
            Ok(())
        };
        save().map_err(|e| format!("output over the cap and not saved: {e}"))?;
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

/// Remove only our aged output files; active and unrelated files are left alone.
fn clean_old_outputs(dir: &Path) {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".txt")) else {
            continue;
        };
        let mut parts = name.rsplitn(4, '-');
        if !parts
            .by_ref()
            .take(3)
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            || parts.next().is_none()
        {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age >= Duration::from_secs(24 * 60 * 60))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        for path in self.owned.get_mut().drain(..) {
            let _ = fs::remove_file(path);
        }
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

fn output_read(context: &Context, arguments: &Value) -> Outcome {
    let id = argument(arguments, "id")?;
    if !matches!(
        Path::new(id).components().collect::<Vec<_>>().as_slice(),
        [Component::Normal(_)]
    ) {
        return Err("invalid output id".into());
    }
    let root_meta = fs::symlink_metadata(&context.output_root)
        .map_err(|e| format!("output directory unavailable: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("invalid output directory".into());
    }
    let dir_meta = fs::symlink_metadata(&context.output_dir)
        .map_err(|e| format!("output directory unavailable: {e}"))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err("invalid output directory".into());
    }
    let offset = arguments["offset"]
        .as_u64()
        .ok_or("offset must be a non-negative integer")?;
    let path = inside(&context.output_dir, id)
        .map_err(|_| format!("not a path inside the output folder: {id}"))?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot open output: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if offset > size {
        return Err("offset exceeds output size".into());
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = vec![0; ((size - offset).min(30_000).min(context.cap_bytes as u64)) as usize];
    file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && offset + (bytes.len() as u64) < size => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|e| e.to_string())?
        }
        Err(_) => return Err("output is not UTF-8 or offset is not a character boundary".into()),
    };
    let mut end = text.len();
    loop {
        let next = offset + end as u64;
        let result =
            json!({"content": &text[..end], "next_offset": next, "eof": next == size}).to_string();
        if result.len() <= context.cap_bytes.min(32_000) {
            if end == 0 && offset < size {
                return Err("output cap too small for next character".into());
            }
            return Ok(result);
        }
        if end == 0 {
            return Err("output cap too small for response".into());
        }
        end /= 2;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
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
    let path = inside(&skill, "SKILL.md")?;
    fs::read_to_string(path).map_err(|_| format!("no skill named {name}"))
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
            if name.chars().any(char::is_control) {
                continue;
            }
            let Ok(skill) = inside(dir, &name) else {
                continue;
            };
            let Ok(path) = inside(&skill, "SKILL.md") else {
                continue;
            };
            let Ok(text) = fs::read_to_string(path) else {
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

/// Tools of the optional modules, in registration order.
fn module_tools() -> impl Iterator<Item = &'static Tool> {
    let tools = crate::approvals::tools().iter();
    #[cfg(feature = "plane")]
    let tools = tools.chain(crate::delegation::tools());
    #[cfg(feature = "plane")]
    let tools = tools.chain(crate::channels::tools());
    #[cfg(feature = "websearch")]
    let tools = tools.chain(crate::websearch::tools());
    #[cfg(feature = "tables")]
    let tools = tools.chain(crate::tables::tools());
    #[cfg(feature = "sites")]
    let tools = tools.chain(crate::sites::tools());
    tools
}

/// The built-in tools followed by the tools of the optional modules.
fn all_tools() -> impl Iterator<Item = &'static Tool> {
    TOOLS.iter().chain(module_tools())
}
