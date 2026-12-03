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

/// State each worker CLI keeps in the home directory and must read and write:
/// its configuration, its sign-in (refreshed tokens are written back) and its
/// session files.
fn cli_state(worker: &str) -> &'static [&'static str] {
    match worker {
        "claude" => &[".claude", ".claude.json"],
        "codex" => &[".codex"],
        "agy" => &[".gemini"],
        _ => &[],
    }
}

/// `[sandbox]` in `falcon.toml`.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    mode: Option<String>,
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
    skills_dir: Option<PathBuf>,
    agents_dir: Option<PathBuf>,
}

/// What a sandboxed worker may touch. Every path is absolute and canonical.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Policy {
    pub backend: Backend,
    /// The Falcon root: readable and writable, and the default directory.
    pub workspace: PathBuf,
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

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Policy {
    /// The policy for a worker of kind `worker` in Falcon root `root`, or `None`
    /// with `[sandbox] mode = "off"`.
    pub(crate) fn for_worker(root: &Path, worker: &str) -> Result<Option<Self>> {
        let text = std::fs::read_to_string(root.join("falcon.toml"))?;
        let file: File = toml::from_str(&text)
            .map_err(|e| format!("invalid [sandbox] section in falcon.toml: {}", e.message()))?;
        let settings = file.sandbox.unwrap_or_default();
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
            write.extend(cli_state(worker).iter().map(|p| home.join(p)));
        }
        // Falcon itself: the MCP server and the supervisor run from here.
        if let Some(dir) = std::env::current_exe()?.canonicalize()?.parent() {
            read.push(dir.to_path_buf());
        }
        read.extend(file.skills_dir.as_deref().map(resolve));
        read.extend(file.agents_dir.as_deref().map(resolve));
        read.extend(settings.read.iter().map(|p| resolve(p)));
        write.extend(settings.write.iter().map(|p| resolve(p)));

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
        for path in std::iter::once(&root).chain(&read).chain(&write) {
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
        let existing_deny = deny.into_iter().filter(|p| p.exists()).collect();
        Ok(Some(Policy {
            backend,
            workspace: root,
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
        match self.backend {
            #[cfg(target_os = "linux")]
            Backend::Bubblewrap => {
                let mut command = Command::new("bwrap");
                command
                    .args(linux::bubblewrap_args(self, &cwd))
                    .arg("--")
                    .arg(program)
                    .args(args);
                Ok(Prepared {
                    command,
                    temp: None,
                    keep: None,
                })
            }
            #[cfg(target_os = "linux")]
            Backend::Landlock => {
                let temp = self.temp_dir();
                std::fs::create_dir_all(&temp)?;
                let mut command = Command::new(program);
                command.args(args).current_dir(&cwd).env("TMPDIR", &temp);
                let ruleset = linux::landlock(&mut command, self, &temp)?;
                Ok(Prepared {
                    command,
                    temp: Some(temp),
                    keep: Some(ruleset),
                })
            }
            #[cfg(target_os = "macos")]
            Backend::Seatbelt => {
                let temp = self.temp_dir();
                std::fs::create_dir_all(&temp)?;
                let temp = temp.canonicalize()?;
                let mut command = Command::new(macos::SANDBOX_EXEC);
                command
                    .arg("-p")
                    .arg(macos::profile(self, &temp))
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
        let attr = RulesetAttr {
            handled_access_fs: handled,
        };
        // SAFETY: `attr` is a valid ruleset attribute of the given size.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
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
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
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
        Ok(ruleset)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Policy;
    use std::path::Path;

    pub(super) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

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

    /// The per-user cache directory (`/var/folders/.../C`), written by system
    /// tools such as `xcrun`.
    fn user_cache_dir() -> Option<std::path::PathBuf> {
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

    /// Reads are allowed except inside the home directory, where only the listed
    /// paths are readable; writes only to the workspace, the writable paths, the
    /// private temp directory, the user cache and terminal devices. Later rules
    /// win in SBPL, so the protected paths come last.
    pub(super) fn profile(policy: &Policy, temp: &Path) -> String {
        let mut p = String::from(
            "(version 1)\n(deny default)\n(allow process-exec process-fork signal sysctl-read mach-lookup ipc-posix-shm iokit-open pseudo-tty network* system-socket file-ioctl)\n(allow file-read*)\n",
        );
        if let Some(home) = &policy.home {
            p.push_str(&format!(
                "(deny file-read-data (subpath {}))\n",
                quote(home)
            ));
        }
        for path in policy
            .read
            .iter()
            .chain(&policy.write)
            .chain([&policy.workspace])
        {
            p.push_str(&format!("(allow file-read* (subpath {}))\n", quote(path)));
        }
        let mut writable: Vec<&Path> = vec![policy.workspace.as_path(), temp];
        writable.extend(policy.write.iter().map(|p| p.as_path()));
        let cache = user_cache_dir();
        writable.extend(cache.as_deref());
        for path in writable {
            p.push_str(&format!("(allow file-write* (subpath {}))\n", quote(path)));
        }
        p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\") (regex #\"^/dev/ttys\"))\n");
        // Unix sockets (such as keytwig's) are reachable only inside the writable
        // paths; the system resolver socket stays open so names still resolve.
        p.push_str("(deny network-outbound (remote unix-socket))\n");
        p.push_str("(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n");
        let mut sockets: Vec<&Path> = vec![policy.workspace.as_path(), temp];
        sockets.extend(policy.write.iter().map(|p| p.as_path()));
        for path in sockets {
            p.push_str(&format!(
                "(allow network-outbound (remote unix-socket (path-regex #\"^{}/\")))\n",
                regex_escape(path)
            ));
        }
        for path in &policy.deny {
            p.push_str(&format!(
                "(deny file-read* file-write* (subpath {}))\n",
                quote(path)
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

    #[test]
    fn unknown_mode_is_refused() {
        assert!(Backend::parse("chroot").is_err());
        assert_eq!(Backend::parse("off").unwrap(), None);
        assert_eq!(Backend::parse("landlock").unwrap(), Some(Backend::Landlock));
    }
}
