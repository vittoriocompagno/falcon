//! Falcon's MCP server for sandboxed workers.
//!
//! A sandboxed worker cannot reach Falcon's database, so its MCP server runs on
//! the host instead: [`Broker`] listens on a Unix socket in the worker's
//! working directory and starts `falcon __mcp --root .. --agent .. --task ..`,
//! with the agent and task Falcon chose, for every connection. Inside the
//! sandbox the CLI starts `falcon __mcp-relay <socket>` ([`relay`]), which only
//! copies bytes. The server keeps Falcon's environment (tool secrets such as
//! the Tavily key), which the worker does not get.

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
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Directory of the sockets, inside the working directory.
const SOCKET_DIR: &str = ".falcon-mcp";

/// A listening socket serving Falcon's MCP server, stopped when dropped.
pub(crate) struct Broker {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    servers: Arc<Mutex<Vec<Child>>>,
}

impl Broker {
    /// Serves `server` (run on the host) on a new socket in `workdir`.
    pub(crate) fn start(workdir: &Path, server: &McpServer) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = workdir.join(SOCKET_DIR);
        std::fs::create_dir_all(&dir)?;
        let socket = dir.join(format!(
            "{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let servers: Arc<Mutex<Vec<Child>>> = Arc::default();
        let (command, args) = (server.command.clone(), server.args.clone());
        let thread = {
            let (stop, servers) = (stop.clone(), servers.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let started = (|| -> std::io::Result<Child> {
                                stream.set_nonblocking(false)?;
                                let input = OwnedFd::from(stream.try_clone()?);
                                Command::new(&command)
                                    .args(&args)
                                    .stdin(Stdio::from(input))
                                    .stdout(Stdio::from(OwnedFd::from(stream)))
                                    .stderr(Stdio::inherit())
                                    .spawn()
                            })();
                            match started {
                                Ok(child) => servers.lock().unwrap().push(child),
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
            socket,
            stop,
            thread: Some(thread),
            servers,
        })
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
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// `falcon __mcp-relay <socket>`: copies stdin to the socket and the socket to
/// stdout until either side closes.
pub(crate) fn relay(args: &[String]) -> Result<()> {
    let [socket] = args else {
        return Err("usage: falcon __mcp-relay <socket>".into());
    };
    let stream = UnixStream::connect(socket)?;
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
