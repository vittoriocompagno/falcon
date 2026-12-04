//! Falcon's MCP server for sandboxed workers.
//!
//! A sandboxed worker cannot reach Falcon's database, so its MCP server runs on
//! the host instead: [`Broker`] listens on a Unix socket and starts `falcon
//! __mcp --root .. --agent .. --task .. --workdir ..`, with the agent, task and
//! working directory Falcon chose, for every connection. Inside the sandbox the
//! CLI starts `falcon __mcp-relay <socket>` ([`relay`]), which only copies
//! bytes. The server keeps Falcon's environment (tool secrets such as the
//! Tavily key), which the worker does not get.
//!
//! Each turn gets its own folder `<root>/.falcon-mcp/<random id>` (mode 0700) with the
//! socket and a random token. Only that turn's sandbox has the folder; the
//! relay sends the token first and the broker drops connections without it, so
//! another worker cannot act as this agent.

use crate::core::McpServer;
use std::{
    error::Error,
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Directory of the per-turn folders, inside the Falcon root.
const SOCKET_DIR: &str = ".falcon-mcp";
/// The token file next to the socket.
const TOKEN: &str = "token";
/// The file with the id of the Falcon process that owns a turn's folder.
const OWNER: &str = "pid";
/// A folder without an owner file is left alone this long: it may be one that
/// another Falcon is creating right now.
const UNOWNED_GRACE: Duration = Duration::from_secs(60);
/// Longest token line the broker reads.
const TOKEN_MAX: usize = 128;

/// A listening socket serving Falcon's MCP server, stopped when dropped.
pub(crate) struct Broker {
    dir: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    servers: Arc<Mutex<Vec<Child>>>,
}

impl Broker {
    /// Serves `server` (run on the host) for one turn, in a new folder under
    /// `root`; the tools resolve the worker's files in `workdir`.
    pub(crate) fn start(root: &Path, workdir: &Path, server: &McpServer) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let token = random_hex()?;
        let parent = root.join(SOCKET_DIR);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&parent)?;
        remove_orphans(&parent);
        // A short random name: macOS limits socket paths to 103 bytes, and a
        // temporary root there is already about 75. A taken name is retried.
        let mut attempt = 0;
        let dir = loop {
            let dir = parent.join(&random_hex()?[..8]);
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                    attempt += 1
                }
                Err(error) => return Err(error.into()),
            }
        };
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(OWNER))?
            .write_all(std::process::id().to_string().as_bytes())?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(TOKEN))?
            .write_all(token.as_bytes())?;
        // Short name: macOS limits socket paths to 104 bytes.
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let servers: Arc<Mutex<Vec<Child>>> = Arc::default();
        let command = server.command.clone();
        let mut args = server.args.clone();
        args.push("--workdir".into());
        args.push(
            workdir
                .to_str()
                .ok_or("working directory path is not UTF-8")?
                .to_owned(),
        );
        let thread = {
            let (stop, servers) = (stop.clone(), servers.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let started = (|| -> std::io::Result<Option<Child>> {
                                stream.set_nonblocking(false)?;
                                if !authenticated(&mut stream, &token)? {
                                    return Ok(None);
                                }
                                let input = OwnedFd::from(stream.try_clone()?);
                                Command::new(&command)
                                    .args(&args)
                                    .stdin(Stdio::from(input))
                                    .stdout(Stdio::from(OwnedFd::from(stream)))
                                    .stderr(Stdio::inherit())
                                    .spawn()
                                    .map(Some)
                            })();
                            match started {
                                Ok(Some(child)) => servers.lock().unwrap().push(child),
                                Ok(None) => eprintln!(
                                    "falcon: MCP socket: connection without this turn's token refused"
                                ),
                                Err(error) => eprintln!("falcon: MCP server: {error}"),
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(error) => {
                            eprintln!("falcon: MCP socket: {error}");
                            thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            })
        };
        Ok(Self {
            dir,
            socket,
            stop,
            thread: Some(thread),
            servers,
        })
    }

    /// The turn's folder: the sandbox must make it writable (socket access).
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// How the CLI inside the sandbox reaches the server.
    pub(crate) fn relayed(&self) -> Result<McpServer> {
        let socket = self
            .socket
            .to_str()
            .ok_or("MCP socket path is not UTF-8")?
            .to_owned();
        Ok(McpServer {
            command: std::env::current_exe()?,
            args: vec!["__mcp-relay".into(), socket],
        })
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        for mut child in self.servers.lock().unwrap().drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Removes the turn folders whose Falcon process is gone (killed with
/// `kill -9`, say, so its `Drop` never ran): their socket and token are of no
/// use to anyone. Errors are ignored; the next start tries again.
fn remove_orphans(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let owner = std::fs::read_to_string(dir.join(OWNER))
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok());
        let orphan = match owner {
            Some(pid) => !alive(pid),
            None => entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > UNOWNED_GRACE)),
        };
        if orphan {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Whether process `pid` exists (a process of another user counts too).
fn alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// 32 random hexadecimal digits.
fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Reads the first line of `stream` and checks it against `token`.
fn authenticated(stream: &mut UnixStream, token: &str) -> std::io::Result<bool> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = Vec::with_capacity(token.len());
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) if line.len() < TOKEN_MAX => line.push(byte[0]),
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    stream.set_read_timeout(None)?;
    // Same time whatever the first differing byte.
    let same = line.len() == token.len()
        && line
            .iter()
            .zip(token.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    Ok(same)
}

/// `falcon __mcp-relay <socket>`: copies stdin to the socket and the socket to
/// stdout until either side closes.
pub(crate) fn relay(args: &[String]) -> Result<()> {
    let [socket] = args else {
        return Err("usage: falcon __mcp-relay <socket>".into());
    };
    let token = std::fs::read_to_string(
        Path::new(socket)
            .parent()
            .ok_or("invalid MCP socket path")?
            .join(TOKEN),
    )?;
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(format!("{}\n", token.trim()).as_bytes())?;
    let mut to_server = stream.try_clone()?;
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; 8192];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_server.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to_server.shutdown(std::net::Shutdown::Write);
    });
    let mut from_server = stream;
    let mut stdout = std::io::stdout().lock();
    let mut buffer = [0u8; 8192];
    loop {
        match from_server.read(&mut buffer)? {
            0 => break,
            n => {
                stdout.write_all(&buffer[..n])?;
                stdout.flush()?;
            }
        }
    }
    Ok(())
}
