//! Worker sandbox: the worker CLIs (Claude, Codex, agy) and everything they start,
//! Falcon's MCP server included, run confined to the Falcon root.
//!
//! The design follows ZeroClaw's runtime security layer (zeroclaw-labs/zeroclaw,
//! `crates/zeroclaw-runtime/src/security`, Apache-2.0 OR MIT; see
//! `docs/sandbox.md`); the code here is Falcon's own.
//!
//! One [`Policy`] describes what a worker may touch, and each backend enforces it:
//! - Bubblewrap (Linux): a new mount namespace that contains only the system
//!   directories, the allowed paths and a private `/tmp`; the rest of the home
//!   directory, `/run/user` and the vault simply do not exist inside.
//! - Landlock (Linux, when Bubblewrap is missing or cannot create namespaces): the
//!   kernel refuses reads and writes outside the allowed paths.
//! - Seatbelt (macOS): a `sandbox-exec` profile with the same lists.
//!
//! `[sandbox] mode` is `auto` by default: the first backend that works, and an
//! error when none does. Only `mode = "off"` runs workers unconfined.

use serde::Deserialize;
use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Variable carrying the policy from Falcon to its `__supervise` process.
pub(crate) const POLICY_VAR: &str = "FALCON_SANDBOX";

/// Tool installs under the home directory a worker CLI may run from, read-only.
const HOME_TOOLS: &[&str] = &[
    ".local/bin",
    ".local/share/mise",
    ".local/lib",
    ".nvm",
    ".volta",
    ".bun",
    ".npm-global",
];

/// Paths no policy may expose, whatever `falcon.toml` says: SSH and GPG keys,
/// the keytwig vault and identity, cloud and registry credentials.
const PROTECTED_HOME: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config/keytwig",
    ".local/share/keytwig",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".config/gh",
    ".git-credentials",
];

/// The directory a worker CLI keeps under the home directory, and how much of it
/// the worker sees. Whatever the CLI reads as configuration or instructions
/// (settings, hooks, `AGENTS.md`, `CLAUDE.md`, prompts, skills, agents), and
/// would read again in later sessions outside the sandbox, stays read-only, and
/// so do names that do not exist yet: a worker must not leave something there.
struct CliHome {
    /// The directory, relative to the home directory.
    dir: &'static str,
    /// Entries written back to the host: the sign-in, whose refreshed tokens
    /// the user's own sessions need.
    writable: &'static [&'static str],
    /// Bubblewrap mounts the entries one by one into the empty home directory,
    /// so anything else the CLI creates (sessions, logs, caches, new files)
    /// stays inside the sandbox and is lost. `Some` lists the entries shown
    /// read-only (a trailing `*` matches a prefix); `None` shows every entry
    /// except `private`.
    shown: Option<&'static [&'static str]>,
    /// Entries never shown (`shown: None`): the sandbox starts them empty.
    /// Session files a CLI sources or replays later belong here.
    private: &'static [&'static str],
    /// Landlock and Seatbelt cannot give the worker an empty copy, so they show
    /// the directory read-only and these entries writable in place; `None`
    /// refuses the worker with those backends.
    in_place: Option<&'static [&'static str]>,
    /// Files in the home directory itself, read-only.
    files: &'static [&'static str],
}

fn cli_home(worker: &str) -> Option<CliHome> {
    match worker {
        "claude" => Some(CliHome {
            dir: ".claude",
            writable: &[".credentials.json", ".credentials.lock"],
            shown: None,
            private: &[
                "projects",
                "sessions",
                "session-env",
                "shell-snapshots",
                "todos",
                "statsig",
                "file-history",
                "history.jsonl",
                "debug",
                "tasks",
                "telemetry",
                "cache",
                "plans",
                "paste-cache",
                "ide",
                "backups",
                "mcp-needs-auth-cache.json",
                "stats-cache.json",
                ".last-cleanup",
            ],
            // Nothing a later session sources or loads as instructions: not
            // session-env or shell-snapshots (sourced before commands), not
            // other projects' memory, todos or file history. The worker's own
            // project folder is added for its transcript.
            in_place: Some(&[
                "statsig",
                "telemetry",
                "debug",
                "cache",
                "sessions",
                "stats-cache.json",
                ".last-cleanup",
            ]),
            files: &[".claude.json"],
        }),
        // Codex writes its state (databases, sessions, logs, caches) inside
        // ~/.codex by renaming files there; only the sign-in and the
        // installation id reach the host, the rest is fresh in the sandbox.
        // Its memories are not shown either: they are loaded into later
        // sessions.
        "codex" => Some(CliHome {
            dir: ".codex",
            writable: &[
                "auth.json",
                "auth.json.lock",
                "auth.lock",
                "installation_id",
            ],
            shown: Some(&[
                "config*",
                "hooks*",
                "AGENTS*",
                "requirements*",
                "managed_config*",
                "rules",
                "skills",
                "plugins",
                "packages",
                "prompts",
                "agents",
                ".hook-trust",
            ]),
            private: &[],
            in_place: None,
            files: &[],
        }),
        _ => None,
    }
}

/// Files a CLI reads as instructions or configuration from its working
/// directory. The work directory keeps the agent's files between turns, so one
/// turn (misled by a web page, say) could leave instructions there that every
/// later turn of the agent follows; Falcon removes them before each turn. The
/// agent's instructions come only from its `AGENTS.md` in the agents folder.
const SELF_INSTRUCTIONS: &[&str] = &[
    "CLAUDE.md",
    "CLAUDE.local.md",
    "AGENTS.md",
    "AGENTS.override.md",
    "GEMINI.md",
    ".claude",
    ".codex",
    ".mcp.json",
];

/// Removes `path` (file, symlink or folder) if present, with a notice.
fn forget(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let removed = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Ok(()) => eprintln!(
            "falcon: removed {} left by an earlier turn: workers do not keep instructions between turns",
            path.display()
        ),
        Err(error) => eprintln!("falcon: cannot remove {}: {error}", path.display()),
    }
}

/// Whether `name` matches `pattern` (`*` only at the end).
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// The folder Claude Code keeps a project's sessions in: the project path with
/// every character other than ASCII letters and digits turned into `-`.
fn claude_project(home: &Path, workspace: &Path) -> PathBuf {
    let name: String = workspace
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    home.join(".claude/projects").join(name)
}

/// The read-only and writable paths of `cli` for `backend`.
fn cli_paths(
    cli: &CliHome,
    home: &Path,
    workspace: &Path,
    backend: Backend,
    worker: &str,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let dir = home.join(cli.dir);
    let mut read: Vec<PathBuf> = cli
        .files
        .iter()
        .map(|f| home.join(f))
        .filter(|p| p.exists())
        .collect();
    let mut write = Vec::new();
    if backend == Backend::Bubblewrap {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for name in names {
            let path = dir.join(&name);
            if cli.writable.contains(&name.as_str()) {
                // A sign-in that is a symlink is not followed out of the folder.
                if !path.is_symlink() {
                    write.push(path);
                }
            } else if match cli.shown {
                Some(shown) => shown.iter().any(|p| matches(p, &name)),
                None => !cli.private.contains(&name.as_str()),
            } {
                read.push(path);
            }
        }
        return Ok((read, write));
    }
    let Some(in_place) = cli.in_place else {
        return Err(format!(
            "the {worker} worker needs Bubblewrap: {} cannot keep {} read-only while giving the worker a private copy of the rest (install bubblewrap and use [sandbox] mode = \"auto\" or \"bubblewrap\")",
            backend.name(),
            dir.display()
        )
        .into());
    };
    if dir.exists() {
        read.push(dir.clone());
        // Landlock and Seatbelt check the file a symlink points to: its target
        // is shown read-only too (checked against protected paths later).
        let links = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        read.extend(
            links
                .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
                .filter_map(|e| e.path().canonicalize().ok())
                .filter(|target| !target.starts_with(&dir)),
        );
    }
    write.extend(
        cli.writable
            .iter()
            .chain(in_place)
            .map(|n| dir.join(n))
            .filter(|p| p.exists() && !p.is_symlink()),
    );
    if worker == "claude" && dir.exists() {
        let project = claude_project(home, workspace);
        std::fs::create_dir_all(&project)?;
        // Claude's automatic memory for this project is loaded into every
        // later session: what one turn wrote there would instruct the next.
        forget(&project.join("memory"));
        write.push(project);
    }
    Ok((read, write))
}

/// Default working directory of sandboxed workers, inside the Falcon root.
const DEFAULT_WORKDIR: &str = "work";

/// `[sandbox]` in `falcon.toml`.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    mode: Option<String>,
    /// The only directory a sandboxed worker writes and starts in; relative
    /// paths are inside the Falcon root ("work" by default). It may not contain
    /// the root, its configuration, database or agents.
    #[serde(default)]
    workdir: Option<PathBuf>,
    /// Extra read-only paths.
    #[serde(default)]
    read: Vec<PathBuf>,
    /// Extra writable paths.
    #[serde(default)]
    write: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    sandbox: Option<Settings>,
    database: Option<PathBuf>,
    agents_dir: Option<PathBuf>,
    /// Sections whose secrets only Falcon's MCP server may hold.
    websearch: Option<toml::Value>,
    sites: Option<toml::Value>,
}

/// Environment variables that carry secrets for Falcon's tools (the Tavily key,
/// the Cloudflare token): the MCP server runs outside the sandbox and keeps
/// them, the worker never gets them.
fn tool_secrets(file: &File) -> Vec<String> {
    let named = |section: &Option<toml::Value>, key: &str| {
        section
            .as_ref()
            .and_then(|s| s.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let mut names = vec![
        named(&file.websearch, "tavily_api_key_env")
            .unwrap_or_else(|| "FALCON_TAVILY_API_KEY".into()),
    ];
    names.extend(named(&file.sites, "api_token_env"));
    names
}

/// What a sandboxed worker may touch. Every path is absolute and canonical.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Policy {
    pub backend: Backend,
    /// The working directory: the only writable place besides the CLI's own
    /// state, and where the worker starts.
    pub workspace: PathBuf,
    /// The Falcon root: configuration, database and agents. Not mounted
    /// (Linux) or not readable (macOS), apart from the working directory.
    pub root: PathBuf,
    /// Environment variables removed from the worker.
    pub strip_env: Vec<String>,
    pub home: Option<PathBuf>,
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    /// Protected paths that exist, denied explicitly where a backend needs it.
    pub deny: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Backend {
    Bubblewrap,
    Landlock,
    Seatbelt,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Self::Bubblewrap => "bubblewrap",
            Self::Landlock => "landlock",
            Self::Seatbelt => "seatbelt",
        }
    }

    fn parse(name: &str) -> Result<Option<Self>> {
        Ok(match name {
            "bubblewrap" => Some(Self::Bubblewrap),
            "landlock" => Some(Self::Landlock),
            "seatbelt" => Some(Self::Seatbelt),
            "auto" | "off" => None,
            other => {
                return Err(format!(
                    "[sandbox] mode must be auto, bubblewrap, landlock, seatbelt or off (got {other:?})"
                )
                .into());
            }
        })
    }

    fn available(self) -> std::result::Result<(), String> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Bubblewrap => linux::bubblewrap_works(),
            #[cfg(target_os = "linux")]
            Self::Landlock => linux::landlock_abi().and_then(|abi| {
                if abi >= linux::RESOLVE_UNIX_ABI {
                    Ok(())
                } else {
                    Err(format!(
                        "Landlock ABI {abi} cannot restrict Unix socket connections (needs {}), so the keytwig socket would stay reachable",
                        linux::RESOLVE_UNIX_ABI
                    ))
                }
            }),
            #[cfg(target_os = "macos")]
            Self::Seatbelt => {
                if Path::new(macos::SANDBOX_EXEC).is_file() {
                    Ok(())
                } else {
                    Err(format!("{} not found", macos::SANDBOX_EXEC))
                }
            }
            #[allow(unreachable_patterns)]
            other => Err(format!("{other:?} is not supported on this system")),
        }
    }
}

/// Backends `auto` tries, in order.
fn auto_order() -> &'static [Backend] {
    if cfg!(target_os = "linux") {
        &[Backend::Bubblewrap, Backend::Landlock]
    } else if cfg!(target_os = "macos") {
        &[Backend::Seatbelt]
    } else {
        &[]
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .and_then(|h| h.canonicalize().ok())
}

/// Every protected path, existing or not, made absolute.
fn protected(home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = home
        .map(|home| PROTECTED_HOME.iter().map(|p| home.join(p)).collect())
        .unwrap_or_default();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|r| !r.is_empty()) {
        paths.push(PathBuf::from(runtime).join("keytwig"));
    }
    paths
        .into_iter()
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect()
}

/// `program` as an absolute, canonical path: as given when it has a slash,
/// otherwise the first match on `PATH`.
fn find_program(program: &str) -> Result<PathBuf> {
    let found = if program.contains('/') {
        Some(PathBuf::from(program))
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(program))
            .find(|path| {
                use std::os::unix::fs::PermissionsExt;
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    };
    let found = found.ok_or_else(|| format!("worker executable not found: {program}"))?;
    Ok(found.canonicalize()?)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Policy {
    /// The policy for a worker of kind `worker` in Falcon root `root`, or `None`
    /// with `[sandbox] mode = "off"`.
    pub(crate) fn for_worker(root: &Path, worker: &str, agent: &str) -> Result<Option<Self>> {
        let text = std::fs::read_to_string(root.join("falcon.toml"))?;
        let mut file: File = toml::from_str(&text)
            .map_err(|e| format!("invalid [sandbox] section in falcon.toml: {}", e.message()))?;
        let settings = file.sandbox.take().unwrap_or_default();
        let mode = settings.mode.as_deref().unwrap_or("auto");
        // agy reads its sign-in from the desktop keyring over the D-Bus session
        // bus. Exposing that bus would expose every secret in the keyring and
        // the user's service manager, so agy only runs with the sandbox off.
        if worker == "agy" && mode != "off" {
            return Err("the agy worker cannot run in the sandbox: it reads its sign-in from the desktop keyring over D-Bus, which the sandbox does not expose; set [sandbox] mode = \"off\" to run workers unconfined".into());
        }
        let backend = match Backend::parse(mode)? {
            Some(backend) => {
                backend
                    .available()
                    .map_err(|e| format!("sandbox {mode} is unavailable: {e}"))?;
                backend
            }
            None if mode == "off" => return Ok(None),
            None => {
                let mut reasons = Vec::new();
                let mut found = None;
                for backend in auto_order() {
                    match backend.available() {
                        Ok(()) => {
                            found = Some(*backend);
                            break;
                        }
                        Err(reason) => reasons.push(format!("{backend:?}: {reason}")),
                    }
                }
                found.ok_or_else(|| {
                    format!(
                        "no worker sandbox is available ({}); install Bubblewrap or set [sandbox] mode = \"off\" to run workers unconfined",
                        if reasons.is_empty() { "unsupported system".to_owned() } else { reasons.join("; ") }
                    )
                })?
            }
        };
        let root = root.canonicalize()?;
        let home = home();
        let resolve = |path: &Path| -> PathBuf {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            };
            path.canonicalize().unwrap_or(path)
        };
        let mut read: Vec<PathBuf> = Vec::new();
        let mut write: Vec<PathBuf> = Vec::new();
        if let Some(home) = &home {
            read.extend(
                HOME_TOOLS
                    .iter()
                    .map(|p| home.join(p))
                    .filter(|p| p.exists()),
            );
        }
        // Falcon itself: the MCP relay and the supervisor run from here.
        if let Some(dir) = std::env::current_exe()?.canonicalize()?.parent() {
            read.push(dir.to_path_buf());
        }
        read.extend(settings.read.iter().map(|p| resolve(p)));
        write.extend(settings.write.iter().map(|p| resolve(p)));

        // The working directory, never the root: whatever Falcon reads as
        // configuration or instructions, or runs, stays out of the worker's reach.
        let workdir = resolve(
            settings
                .workdir
                .as_deref()
                .unwrap_or(Path::new(DEFAULT_WORKDIR)),
        );
        std::fs::create_dir_all(&workdir)
            .map_err(|e| format!("sandbox workdir {}: {e}", workdir.display()))?;
        let base = workdir.canonicalize()?;
        let mut falcon_state = vec![root.clone(), root.join("falcon.toml")];
        falcon_state.push(resolve(
            file.database.as_deref().unwrap_or(Path::new("falcon.db")),
        ));
        falcon_state.extend(file.agents_dir.as_deref().map(resolve));
        if let Some(inside) = falcon_state.iter().find(|p| p.starts_with(&base)) {
            return Err(format!(
                "sandbox workdir {} contains {}: Falcon's configuration, database and agents must stay outside it",
                base.display(),
                inside.display()
            )
            .into());
        }
        for path in &write {
            if let Some(inside) = falcon_state[1..].iter().find(|p| overlaps(path, p)) {
                return Err(format!(
                    "sandbox write path {} overlaps Falcon's {}",
                    path.display(),
                    inside.display()
                )
                .into());
            }
        }

        let deny = protected(home.as_deref());
        if let Some(home) = &home
            && home.starts_with(&root)
        {
            return Err(format!(
                "the Falcon root {} contains the home directory: a sandbox there would expose it",
                root.display()
            )
            .into());
        }
        if let Some(home) = &home
            && home.starts_with(&base)
        {
            return Err(format!(
                "sandbox workdir {} contains the home directory",
                base.display()
            )
            .into());
        }
        // Each agent works in its own folder: another agent's files are not
        // there.
        crate::core::single_component(agent)?;
        let workdir = base.join(agent);
        std::fs::create_dir_all(&workdir)?;
        let workdir = workdir.canonicalize()?;
        for name in SELF_INSTRUCTIONS {
            forget(&workdir.join(name));
        }
        if let (Some(home), Some(cli)) = (&home, cli_home(worker)) {
            let (cli_read, cli_write) = cli_paths(&cli, home, &workdir, backend, worker)?;
            // A symlinked entry is shown where it points; the CLI's own files
            // never expose a protected path, Falcon's state or a folder holding
            // the home: such entries are left out.
            let deny = protected(Some(home));
            let shown = |path: &PathBuf| {
                let target = path.canonicalize().unwrap_or_else(|_| path.clone());
                !(deny.iter().any(|d| overlaps(&target, d))
                    || home.starts_with(&target)
                    || falcon_state.iter().any(|f| overlaps(&target, f)))
            };
            read.extend(cli_read.into_iter().filter(&shown));
            write.extend(cli_write.into_iter().filter(&shown));
        }
        for path in std::iter::once(&workdir).chain(&read).chain(&write) {
            if let Some(blocked) = deny.iter().find(|d| overlaps(path, d)) {
                return Err(format!(
                    "sandbox path {} overlaps protected {}",
                    path.display(),
                    blocked.display()
                )
                .into());
            }
        }
        for list in [&mut read, &mut write] {
            list.sort();
            list.dedup();
        }
        // Landlock only adds rights: a read-only path inside a writable one
        // would stay writable, so that policy needs Bubblewrap.
        if backend == Backend::Landlock
            && let Some((inner, outer)) = read
                .iter()
                .find_map(|r| write.iter().find(|w| r.starts_with(w)).map(|w| (r, w)))
        {
            return Err(format!(
                "sandbox landlock cannot keep {} read-only inside the writable {}: the {worker} worker needs Bubblewrap (install bubblewrap, or set [sandbox] mode = \"auto\")",
                inner.display(),
                outer.display()
            )
            .into());
        }
        // Bubblewrap cannot mount over a symlink inside a writable path, so it
        // would stay replaceable.
        if let Some(link) = read
            .iter()
            .find(|r| r.is_symlink() && write.iter().any(|w| r.starts_with(w)))
        {
            return Err(format!(
                "sandbox read path {} is a symlink inside a writable path: it would stay replaceable",
                link.display()
            )
            .into());
        }
        let existing_deny = deny.into_iter().filter(|p| p.exists()).collect();
        Ok(Some(Policy {
            backend,
            workspace: workdir,
            root,
            strip_env: tool_secrets(&file),
            home,
            read,
            write,
            deny: existing_deny,
        }))
    }

    /// One `key<TAB>path` line per entry, for the supervisor's environment.
    pub(crate) fn encode(&self) -> Result<String> {
        let mut out = format!("backend\t{}\n", self.backend.name());
        let mut line = |key: &str, path: &Path| -> Result<()> {
            let text = path
                .to_str()
                .filter(|t| !t.contains(['\n', '\t']))
                .ok_or_else(|| format!("sandbox path is not plain UTF-8: {}", path.display()))?;
            out.push_str(&format!("{key}\t{text}\n"));
            Ok(())
        };
        line("workspace", &self.workspace)?;
        line("root", &self.root)?;
        for name in &self.strip_env {
            line("env", Path::new(name))?;
        }
        if let Some(home) = &self.home {
            line("home", home)?;
        }
        for (key, list) in [
            ("read", &self.read),
            ("write", &self.write),
            ("deny", &self.deny),
        ] {
            for path in list {
                line(key, path)?;
            }
        }
        Ok(out)
    }

    pub(crate) fn decode(text: &str) -> Result<Self> {
        let mut backend = None;
        let mut workspace = None;
        let mut policy = Policy {
            backend: Backend::Landlock,
            workspace: PathBuf::new(),
            root: PathBuf::new(),
            strip_env: Vec::new(),
            home: None,
            read: Vec::new(),
            write: Vec::new(),
            deny: Vec::new(),
        };
        for line in text.lines() {
            let (key, value) = line.split_once('\t').ok_or("invalid sandbox policy")?;
            match key {
                "backend" => backend = Backend::parse(value)?,
                "workspace" => workspace = Some(PathBuf::from(value)),
                "root" => policy.root = PathBuf::from(value),
                "env" => policy.strip_env.push(value.to_owned()),
                "home" => policy.home = Some(PathBuf::from(value)),
                "read" => policy.read.push(PathBuf::from(value)),
                "write" => policy.write.push(PathBuf::from(value)),
                "deny" => policy.deny.push(PathBuf::from(value)),
                _ => return Err("invalid sandbox policy".into()),
            }
        }
        policy.backend = backend.ok_or("sandbox policy without backend")?;
        policy.workspace = workspace.ok_or("sandbox policy without workspace")?;
        Ok(policy)
    }

    /// Private temporary directory inside the workspace, for the backends that
    /// cannot mount a private `/tmp`.
    fn temp_dir(&self) -> PathBuf {
        self.workspace
            .join(".falcon-tmp")
            .join(std::process::id().to_string())
    }

    /// The command that runs `program args` inside this sandbox.
    pub(crate) fn command(&self, program: &str, args: &[String]) -> Result<Prepared> {
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|d| d.canonicalize().ok())
            .filter(|d| d.starts_with(&self.workspace))
            .unwrap_or_else(|| self.workspace.clone());
        // The program as found on the host, readable inside even when it lives
        // somewhere the sandbox does not show (such as the Falcon root).
        let resolved = find_program(program)?;
        let mut this = self.clone();
        if !this
            .read
            .iter()
            .chain(&this.write)
            .any(|p| resolved.starts_with(p))
        {
            this.read.push(resolved.clone());
        }
        let program = resolved.as_os_str();
        let this = &this;
        match self.backend {
            #[cfg(target_os = "linux")]
            Backend::Bubblewrap => {
                let mut command = Command::new("bwrap");
                command
                    .args(linux::bubblewrap_args(this, &cwd))
                    .arg("--")
                    .arg(program)
                    .args(args);
                let keep = linux::scopes_only(&mut command)?;
                Ok(Prepared {
                    command,
                    temp: None,
                    keep,
                })
            }
            #[cfg(target_os = "linux")]
            Backend::Landlock => {
                let temp = this.temp_dir();
                std::fs::create_dir_all(&temp)?;
                let mut command = Command::new(program);
                command.args(args).current_dir(&cwd).env("TMPDIR", &temp);
                let ruleset = linux::landlock(&mut command, this, &temp)?;
                Ok(Prepared {
                    command,
                    temp: Some(temp),
                    keep: Some(ruleset),
                })
            }
            #[cfg(target_os = "macos")]
            Backend::Seatbelt => {
                let temp = this.temp_dir();
                std::fs::create_dir_all(&temp)?;
                let temp = temp.canonicalize()?;
                let mut command = Command::new(macos::SANDBOX_EXEC);
                command
                    .arg("-p")
                    .arg(seatbelt::profile(
                        this,
                        &temp,
                        macos::user_cache_dir().as_deref(),
                    ))
                    .arg(program)
                    .args(args)
                    .current_dir(&cwd)
                    .env("TMPDIR", &temp);
                Ok(Prepared {
                    command,
                    temp: Some(temp),
                    keep: None,
                })
            }
            #[allow(unreachable_patterns)]
            other => Err(format!("sandbox {other:?} is not supported on this system").into()),
        }
    }
}

/// A sandboxed command, ready to spawn.
pub(crate) struct Prepared {
    pub command: Command,
    /// Private temporary directory to remove once the worker has exited.
    pub temp: Option<PathBuf>,
    /// What must stay open until the command is spawned (the Landlock ruleset).
    pub keep: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Policy, Result};
    use std::{
        ffi::{CString, OsString},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{ffi::OsStrExt, process::CommandExt},
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::OnceLock,
    };

    /// System directories every worker reads; symlinks among them (merged `/usr`)
    /// are recreated as symlinks.
    const SYSTEM: &[&str] = &[
        "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/opt", "/nix", "/sys",
    ];

    /// Whether Bubblewrap is installed and may create namespaces here (some
    /// systems forbid unprivileged user namespaces).
    pub(super) fn bubblewrap_works() -> std::result::Result<(), String> {
        static WORKS: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        WORKS
            .get_or_init(|| {
                let out = Command::new("bwrap")
                    .args(["--ro-bind", "/", "/", "--unshare-pid", "--", "true"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .output()
                    .map_err(|e| format!("bwrap could not start: {e}"))?;
                if out.status.success() {
                    Ok(())
                } else {
                    let reason = String::from_utf8_lossy(&out.stderr);
                    Err(format!("bwrap failed: {}", reason.trim()))
                }
            })
            .clone()
    }

    /// `/etc/resolv.conf` often points into `/run`; the directory holding its
    /// target is mounted read-only so names still resolve.
    fn resolver_dir() -> Option<PathBuf> {
        let target = std::fs::canonicalize("/etc/resolv.conf").ok()?;
        let dir = target.parent()?.to_path_buf();
        (!dir.starts_with("/etc") && !dir.starts_with("/usr")).then_some(dir)
    }

    pub(super) fn bubblewrap_args(policy: &Policy, cwd: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--die-with-parent",
            // A new session: no TIOCSTI keystroke injection into the terminal.
            "--new-session",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let mut push =
            |items: &[&std::ffi::OsStr]| args.extend(items.iter().map(|s| s.to_os_string()));
        for dir in SYSTEM {
            let path = Path::new(dir);
            match std::fs::read_link(path) {
                Ok(target) => push(&["--symlink".as_ref(), target.as_os_str(), path.as_os_str()]),
                Err(_) if path.is_dir() => {
                    push(&["--ro-bind".as_ref(), path.as_os_str(), path.as_os_str()]);
                }
                Err(_) => {}
            }
        }
        if let Some(dir) = resolver_dir() {
            push(&["--ro-bind-try".as_ref(), dir.as_os_str(), dir.as_os_str()]);
        }
        push(&[
            "--proc".as_ref(),
            "/proc".as_ref(),
            "--dev".as_ref(),
            "/dev".as_ref(),
        ]);
        push(&["--tmpfs".as_ref(), "/tmp".as_ref()]);
        // The home directory starts empty; allowed entries are mounted into it.
        if let Some(home) = &policy.home {
            push(&["--tmpfs".as_ref(), home.as_os_str()]);
        }
        // Parents before children, so a mount is never hidden by a later one.
        let mut mounts: Vec<(&Path, &str)> = policy
            .read
            .iter()
            .map(|p| (p.as_path(), "--ro-bind-try"))
            .chain(policy.write.iter().map(|p| (p.as_path(), "--bind-try")))
            .chain(std::iter::once((policy.workspace.as_path(), "--bind")))
            .collect();
        // A symlink inside a writable directory cannot be a mount point, and
        // would stay replaceable: such a policy is refused in `for_worker`.
        mounts.sort_by_key(|(path, _)| path.components().count());
        for (path, flag) in mounts {
            push(&[flag.as_ref(), path.as_os_str(), path.as_os_str()]);
        }
        push(&["--setenv".as_ref(), "TMPDIR".as_ref(), "/tmp".as_ref()]);
        push(&["--chdir".as_ref(), cwd.as_os_str()]);
        args
    }

    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    /// Every access right of Landlock ABI 1 (bits 0 to 12).
    const ABI1_ALL: u64 = (1 << 13) - 1;
    const REFER: u64 = 1 << 13;
    const TRUNCATE: u64 = 1 << 14;
    /// Connecting to a Unix socket by path (Landlock ABI 9).
    const RESOLVE_UNIX: u64 = 1 << 16;
    /// The first ABI that can refuse connections to Unix sockets such as keytwig's.
    pub(super) const RESOLVE_UNIX_ABI: i64 = 9;
    const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE;
    const RULE_PATH_BENEATH: libc::c_int = 1;
    const CREATE_RULESET_VERSION: u32 = 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    /// Landlock scopes (ABI 6): no connection to abstract Unix sockets and no
    /// signals to processes outside the sandbox.
    const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
    const SCOPE_SIGNAL: u64 = 1 << 1;
    pub(super) const SCOPE_ABI: i64 = 6;

    /// Creates a ruleset from `attr`.
    fn create_ruleset(attr: &RulesetAttr) -> Result<OwnedFd> {
        // SAFETY: `attr` is a valid ruleset attribute of the given size.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if fd < 0 {
            return Err(format!(
                "landlock_create_ruleset: {}",
                std::io::Error::last_os_error()
            )
            .into());
        }
        // SAFETY: the syscall returned a new descriptor (close-on-exec).
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    /// Makes the process `command` starts enter `ruleset` before `exec`.
    fn enter_before_exec(command: &mut Command, ruleset: &OwnedFd) {
        let ruleset_fd = ruleset.as_raw_fd();
        // SAFETY: only async-signal-safe syscalls run between fork and exec; the
        // ruleset descriptor stays open in the parent until spawn returns.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Under Bubblewrap: the Landlock scopes alone, so the worker cannot reach
    /// the host's abstract Unix sockets (such as X11's). `None` when the kernel
    /// has no scopes (Landlock ABI below 6).
    pub(super) fn scopes_only(command: &mut Command) -> Result<Option<OwnedFd>> {
        if landlock_abi().is_ok_and(|abi| abi >= SCOPE_ABI) {
            let ruleset = create_ruleset(&RulesetAttr {
                handled_access_fs: 0,
                handled_access_net: 0,
                scoped: SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
            })?;
            enter_before_exec(command, &ruleset);
            Ok(Some(ruleset))
        } else {
            Ok(None)
        }
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The Landlock ABI version the kernel supports.
    pub(super) fn landlock_abi() -> std::result::Result<i64, String> {
        // SAFETY: the version query takes no attribute.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        };
        if abi < 1 {
            return Err(format!(
                "Landlock is not enabled: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(abi)
    }

    fn open_path(path: &Path) -> std::io::Result<OwnedFd> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: valid C string; the descriptor is owned by the returned value.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `open` returned a new descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Builds the ruleset in this process and makes the worker enter it before
    /// `exec`: reads of the system directories and the allowed paths, writes of
    /// the workspace, the writable paths, the private temp directory and `/dev`.
    pub(super) fn landlock(command: &mut Command, policy: &Policy, temp: &Path) -> Result<OwnedFd> {
        let abi = landlock_abi()?;
        let mut handled = ABI1_ALL;
        if abi >= 2 {
            handled |= REFER;
        }
        if abi >= 3 {
            handled |= TRUNCATE;
        }
        if abi < RESOLVE_UNIX_ABI {
            return Err(format!(
                "Landlock ABI {abi} cannot restrict Unix socket connections; use Bubblewrap"
            )
            .into());
        }
        handled |= RESOLVE_UNIX;
        let ruleset = create_ruleset(&RulesetAttr {
            handled_access_fs: handled,
            handled_access_net: 0,
            scoped: SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
        })?;
        // Read-only paths get no RESOLVE_UNIX: sockets are reachable only inside the
        // workspace, the private temp directory and the writable paths.
        let read = EXECUTE | READ_FILE | READ_DIR;
        let mut rules: Vec<(PathBuf, u64)> = SYSTEM
            .iter()
            .map(|d| (PathBuf::from(d), read))
            .chain(
                ["/proc", "/dev", "/run/systemd/resolve"]
                    .iter()
                    .map(|d| (PathBuf::from(d), read)),
            )
            .chain(resolver_dir().map(|d| (d, read)))
            .chain(policy.read.iter().map(|p| (p.clone(), read)))
            .chain(
                [&policy.workspace, &temp.to_path_buf()]
                    .into_iter()
                    .chain(&policy.write)
                    .map(|p| (p.clone(), handled)),
            )
            .collect();
        // Character devices such as /dev/null and the terminal are written to.
        rules.push((
            PathBuf::from("/dev"),
            read | WRITE_FILE | (handled & TRUNCATE),
        ));
        for (path, access) in rules {
            let Ok(dir) = open_path(&path) else { continue };
            let access = if path.is_dir() {
                access
            } else {
                access & FILE_RIGHTS
            };
            let rule = PathBeneathAttr {
                allowed_access: access & handled,
                parent_fd: dir.as_raw_fd(),
            };
            // SAFETY: valid rule attribute and descriptors for the duration of the call.
            let added = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset.as_raw_fd(),
                    RULE_PATH_BENEATH,
                    &rule as *const PathBeneathAttr,
                    0u32,
                )
            };
            if added < 0 {
                return Err(format!(
                    "landlock_add_rule {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                )
                .into());
            }
        }
        enter_before_exec(command, &ruleset);
        Ok(ruleset)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    pub(super) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

    /// The per-user cache directory (`/var/folders/.../C`), written by system
    /// tools such as `xcrun`.
    pub(super) fn user_cache_dir() -> Option<std::path::PathBuf> {
        let mut buffer = vec![0u8; 1024];
        // SAFETY: the buffer is valid for its length.
        let len = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_CACHE_DIR,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if len == 0 || len > buffer.len() {
            return None;
        }
        buffer.truncate(len - 1);
        std::path::PathBuf::from(String::from_utf8(buffer).ok()?)
            .canonicalize()
            .ok()
    }
}

/// The Seatbelt profile (macOS). Plain text generation, built on every system
/// so its tests run where the CI has no Mac.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod seatbelt {
    use super::Policy;
    use std::path::{Path, PathBuf};

    /// `path` as a literal inside an SBPL `#"..."` regular expression.
    fn regex_escape(path: &Path) -> String {
        let mut out = String::new();
        for c in path.to_string_lossy().chars() {
            if "\\.^$|?*+()[]{}\"".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }

    fn quote(path: &Path) -> String {
        let text = path.to_string_lossy();
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// `path` with every symlink resolved: Seatbelt compares the real path of a
    /// file (on macOS `/var` and `/tmp` are links into `/private`), so a rule
    /// written with the link never matches. A path that does not exist yet
    /// keeps its missing tail on top of its deepest existing ancestor.
    pub(super) fn real(path: &Path) -> PathBuf {
        let mut missing = Vec::new();
        let mut current = path;
        loop {
            if let Ok(found) = current.canonicalize() {
                return missing
                    .iter()
                    .rev()
                    .fold(found, |real: PathBuf, name| real.join(name));
            }
            match (current.parent(), current.file_name()) {
                (Some(parent), Some(name)) => {
                    missing.push(name.to_os_string());
                    current = parent;
                }
                _ => return path.to_path_buf(),
            }
        }
    }

    /// `(require-any (subpath a) (subpath b) ...)`, or `None` for no paths.
    fn any_of(paths: &[PathBuf]) -> Option<String> {
        if paths.is_empty() {
            return None;
        }
        let items: Vec<String> = paths
            .iter()
            .map(|p| format!("(subpath {})", quote(p)))
            .collect();
        Some(format!("(require-any {})", items.join(" ")))
    }

    /// The profile for `policy`. Every rule after `(deny default)` allows:
    /// nothing is allowed by one rule and taken back by a later one, so the
    /// profile means the same whatever precedence Seatbelt gives to
    /// overlapping rules. Exceptions are written into each rule instead
    /// (`require-not`).
    ///
    /// Reads: file metadata everywhere except the protected paths; contents
    /// everywhere except the Falcon root, the home directory and the protected
    /// paths, plus the allowed paths. Writes: the workspace, the writable paths,
    /// the private temp directory, the user cache and terminal devices, minus
    /// read-only entries inside them. Unix socket connections: the writable
    /// paths and the system resolver.
    pub(super) fn profile(policy: &Policy, temp: &Path, cache: Option<&Path>) -> String {
        let all = |list: &[PathBuf]| list.iter().map(|p| real(p)).collect::<Vec<_>>();
        let root = real(&policy.root);
        let workspace = real(&policy.workspace);
        let temp = real(temp);
        let home = policy.home.as_deref().map(real);
        let read = all(&policy.read);
        let write = all(&policy.write);
        let protected = all(&policy.deny);
        let mut p = String::from(
            "(version 1)\n(deny default)\n(allow process-exec process-fork sysctl-read mach-lookup ipc-posix-shm iokit-open pseudo-tty system-socket file-ioctl file-map-executable)\n(allow signal (target same-sandbox))\n(allow process-info* (target same-sandbox))\n",
        );
        match any_of(&protected) {
            Some(filter) => p.push_str(&format!(
                "(allow file-read-metadata (require-not {filter}))\n"
            )),
            None => p.push_str("(allow file-read-metadata)\n"),
        }
        let mut hidden = vec![root.clone()];
        hidden.extend(home);
        hidden.extend(protected.iter().cloned());
        if let Some(filter) = any_of(&hidden) {
            p.push_str(&format!("(allow file-read* (require-not {filter}))\n"));
        }
        let mut readable: Vec<&PathBuf> = read.iter().chain(&write).collect();
        readable.push(&workspace);
        readable.push(&temp);
        for path in readable {
            p.push_str(&format!("(allow file-read* (subpath {}))\n", quote(path)));
        }
        // getcwd walks up from the working directory: the listings (names
        // only, not contents) of its folders inside the root.
        for folder in workspace
            .ancestors()
            .skip(1)
            .take_while(|a| a.starts_with(&root))
        {
            p.push_str(&format!(
                "(allow file-read-data (literal {}))\n",
                quote(folder)
            ));
        }
        let mut writable: Vec<PathBuf> = vec![workspace.clone(), temp.clone()];
        writable.extend(write.iter().cloned());
        writable.extend(cache.map(real));
        for path in &writable {
            // Read-only entries inside a writable directory (Codex's
            // configuration inside ~/.codex) are left out of the rule.
            let inside: Vec<PathBuf> = read
                .iter()
                .filter(|r| r.starts_with(path) && *r != path)
                .cloned()
                .collect();
            match any_of(&inside) {
                Some(filter) => p.push_str(&format!(
                    "(allow file-write* (require-all (subpath {}) (require-not {filter})))\n",
                    quote(path)
                )),
                None => p.push_str(&format!("(allow file-write* (subpath {}))\n", quote(path))),
            }
        }
        p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\") (regex #\"^/dev/ttys\"))\n");
        // Network: IP anywhere; Unix sockets (such as keytwig's) only inside the
        // writable paths, plus the system resolver so names still resolve.
        p.push_str("(allow network-bind network-inbound)\n");
        p.push_str("(allow network-outbound (remote ip \"*:*\"))\n");
        p.push_str("(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n");
        let mut sockets: Vec<&PathBuf> = vec![&workspace, &temp];
        sockets.extend(write.iter());
        for path in sockets {
            p.push_str(&format!(
                "(allow network-outbound (remote unix-socket (path-regex #\"^{}/\")))\n",
                regex_escape(path)
            ));
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_paths_overlap_checks_both_ways() {
        let ssh = Path::new("/home/u/.ssh");
        assert!(overlaps(Path::new("/home/u/.ssh/id"), ssh));
        assert!(overlaps(Path::new("/home/u"), ssh));
        assert!(!overlaps(Path::new("/home/u/.sshx"), ssh));
    }

    /// A layout like macOS: `var` is a symlink to `private/var`, and every path
    /// Falcon hands over goes through the link.
    fn linked_policy() -> (tempfile::TempDir, Policy, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let real_base = base.path().canonicalize().unwrap();
        let private = real_base.join("private/var/folders/T");
        std::fs::create_dir_all(&private).unwrap();
        std::os::unix::fs::symlink(real_base.join("private/var"), real_base.join("var")).unwrap();
        let linked = real_base.join("var/folders/T");
        for dir in ["root/work/tester", "home/.claude/projects", "home/.ssh"] {
            std::fs::create_dir_all(linked.join(dir)).unwrap();
        }
        let policy = Policy {
            backend: Backend::Seatbelt,
            workspace: linked.join("root/work/tester"),
            root: linked.join("root"),
            strip_env: Vec::new(),
            home: Some(linked.join("home")),
            read: vec![
                linked.join("home/.claude"),
                linked.join("home/.claude/settings.json"),
            ],
            write: vec![
                linked.join("home/.claude/projects"),
                linked.join("root/.falcon-mcp/ab12cd34"),
            ],
            deny: vec![linked.join("home/.ssh")],
        };
        (base, policy, linked, private)
    }

    #[test]
    fn seatbelt_profile_uses_real_paths() {
        let (_base, policy, linked, private) = linked_policy();
        let temp = linked.join("root/work/tester/.falcon-tmp/1");
        let profile = seatbelt::profile(&policy, &temp, Some(&linked.join("C")));
        let linked_text = linked.to_string_lossy().into_owned();
        assert!(!profile.contains(&linked_text), "{profile}");
        let real = private.to_string_lossy().into_owned();
        for path in [
            "root/work/tester",
            "root/work/tester/.falcon-tmp/1",
            "home/.claude/projects",
            "root/.falcon-mcp/ab12cd34",
            "home/.ssh",
            "C",
        ] {
            assert!(
                profile.contains(&format!("\"{real}/{path}\"")),
                "{path}\n{profile}"
            );
        }
        // A path that does not exist yet keeps its tail on the real ancestor.
        assert_eq!(
            seatbelt::real(&linked.join("missing/file")),
            private.join("missing/file")
        );
    }

    #[test]
    fn seatbelt_profile_only_allows_after_the_default_deny() {
        let (_base, policy, linked, private) = linked_policy();
        let profile = seatbelt::profile(&policy, &linked.join("root/work/tester/t"), None);
        // No rule takes back what another allows: the meaning does not depend on
        // which overlapping rule Seatbelt prefers.
        assert_eq!(profile.matches("(deny").count(), 1, "{profile}");
        assert!(profile.starts_with("(version 1)\n(deny default)\n"));
        let mut depth = 0i64;
        for c in profile.chars() {
            depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            assert!(depth >= 0, "{profile}");
        }
        assert_eq!(depth, 0, "unbalanced parentheses\n{profile}");
        let real = private.to_string_lossy().into_owned();
        // Contents of the root, the home and protected paths are left out of the
        // broad read rule; metadata of protected paths too.
        assert!(profile.contains(&format!(
            "(allow file-read* (require-not (require-any (subpath \"{real}/root\") (subpath \"{real}/home\") (subpath \"{real}/home/.ssh\"))))"
        )), "{profile}");
        assert!(profile.contains(&format!(
            "(allow file-read-metadata (require-not (require-any (subpath \"{real}/home/.ssh\"))))"
        )), "{profile}");
        // getcwd: listings of the working directory's folders inside the root.
        for folder in ["root", "root/work"] {
            assert!(
                profile.contains(&format!(
                    "(allow file-read-data (literal \"{real}/{folder}\"))"
                )),
                "{profile}"
            );
        }
        assert!(
            !profile.contains(&format!("(literal \"{real}\")")),
            "{profile}"
        );
        // A read-only entry inside a writable path is cut out of the write rule.
        assert!(!profile.contains(&format!(
            "(allow file-write* (subpath \"{real}/home/.claude\"))"
        )));
        assert!(profile.contains(&format!(
            "(allow file-write* (subpath \"{real}/home/.claude/projects\"))"
        )));
        assert!(profile.contains(&format!("(allow network-outbound (remote unix-socket (path-regex #\"^{}/root/\\.falcon-mcp/ab12cd34/\")))", real.replace('.', "\\."))), "{profile}");
    }

    #[test]
    fn unknown_mode_is_refused() {
        assert!(Backend::parse("chroot").is_err());
        assert_eq!(Backend::parse("off").unwrap(), None);
        assert_eq!(Backend::parse("landlock").unwrap(), Some(Backend::Landlock));
    }
}
