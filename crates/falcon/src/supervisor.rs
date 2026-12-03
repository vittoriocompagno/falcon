#[cfg(all(
    unix,
    any(
        feature = "worker-claude",
        feature = "worker-codex",
        feature = "worker-agy"
    )
))]
use std::os::unix::process::CommandExt;
use std::{
    error::Error,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
use std::{
    io::Read,
    path::Path,
    process::{Child, ExitStatus},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
};

/// How often the supervisor checks that Falcon is still alive while the worker runs.
const PARENT_CHECK: Duration = Duration::from_millis(500);

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
pub(crate) fn command(
    program: &Path,
    timeout: u64,
    sandbox: Option<&crate::sandbox::Policy>,
) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__supervise")
        .arg(std::process::id().to_string())
        .arg(timeout.to_string())
        .arg(program);
    // The supervisor starts the worker inside the sandbox; without a policy the
    // worker runs unconfined (`[sandbox] mode = "off"`).
    match sandbox {
        Some(policy) => {
            // Secrets of Falcon's tools stay with the MCP server, outside.
            for name in &policy.strip_env {
                command.env_remove(name);
            }
            command
                .env(crate::sandbox::POLICY_VAR, policy.encode()?)
                .current_dir(&policy.workspace)
        }
        None => command.env_remove(crate::sandbox::POLICY_VAR),
    };
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

/// Extra time Falcon gives the supervisor to enforce the timeout itself.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
const DEADLINE_GRACE: Duration = Duration::from_secs(5);
/// How long output may keep flowing after the worker exited. A process that left
/// the worker's group can hold the pipe open forever; Falcon stops reading then.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
/// Longest stdout line kept in memory.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
const STDERR_TAIL_BYTES: usize = 2048;

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
enum Event {
    Stdout(Vec<u8>),
    StdoutEnd,
    Stderr(Vec<u8>),
    StderrEnd,
    Exited(Result<(), String>),
}

/// A worker started under the supervisor, read line by line with a hard deadline.
///
/// The deadline holds even when a descendant leaves the process group and keeps the
/// output pipe open: Falcon never blocks on a read, it waits on a channel fed by
/// reader threads. When the supervisor exits, the rest of its process group is
/// killed before the supervisor is reaped, so the group id cannot be reused.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
pub(crate) struct Supervised {
    child: Child,
    events: Receiver<Event>,
    deadline: Instant,
    exited_at: Option<Instant>,
    status: Option<ExitStatus>,
    wait_error: Option<String>,
    scanned: usize,
    stdout_open: bool,
    stderr_open: bool,
    pending: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

/// What is left once the worker output is over.
#[cfg(any(feature = "worker-claude", feature = "worker-agy"))]
pub(crate) struct Finished {
    pub status: Option<ExitStatus>,
    wait_error: Option<String>,
    pub timed_out: bool,
    /// Last part of stderr, empty or starting with ": ".
    pub stderr: String,
}

#[cfg(any(feature = "worker-claude", feature = "worker-agy"))]
impl Finished {
    pub(crate) fn success(&self) -> bool {
        !self.timed_out && self.status.is_some_and(|status| status.success())
    }

    pub(crate) fn describe(&self) -> String {
        if self.timed_out {
            "timed out".to_owned()
        } else if let Some(error) = &self.wait_error {
            error.clone()
        } else {
            match self.status {
                Some(status) => status.to_string(),
                None => "no exit status".to_owned(),
            }
        }
    }
}

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
impl Supervised {
    /// Spawns a command built by [`command`]; stdout is always piped, stderr is
    /// collected when the caller asked for a pipe.
    pub(crate) fn spawn(mut command: Command, timeout: u64) -> Result<Self, Box<dyn Error>> {
        let mut child = command.stdout(Stdio::piped()).spawn()?;
        let (sender, events) = mpsc::channel();
        let stdout = child.stdout.take().ok_or("worker stdout unavailable")?;
        forward(stdout, sender.clone(), Event::Stdout, Event::StdoutEnd);
        let stderr_open = match child.stderr.take() {
            Some(stderr) => {
                forward(stderr, sender.clone(), Event::Stderr, Event::StderrEnd);
                true
            }
            None => false,
        };
        watch_exit(child.id(), sender);
        Ok(Self {
            child,
            events,
            deadline: Instant::now() + Duration::from_secs(timeout) + DEADLINE_GRACE,
            exited_at: None,
            status: None,
            wait_error: None,
            scanned: 0,
            stdout_open: true,
            stderr_open,
            pending: Vec::new(),
            stderr: Vec::new(),
            timed_out: false,
        })
    }

    #[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
    pub(crate) fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Next stdout line without its newline; `None` once the output is over, the
    /// worker exited and stopped writing, or the deadline passed.
    pub(crate) fn next_line(&mut self) -> Result<Option<String>, Box<dyn Error>> {
        loop {
            if let Some(error) = &self.wait_error {
                return Err(error.clone().into());
            }
            if self.exited_at.is_none() && Instant::now() >= self.deadline {
                self.timed_out = true;
                self.stop();
                return Ok(None);
            }
            if let Some(end) = self.pending[self.scanned..]
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| i + self.scanned)
            {
                self.scanned = 0;
                let mut line: Vec<u8> = self.pending.drain(..=end).collect();
                line.pop();
                return Ok(Some(String::from_utf8(line)?));
            }
            self.scanned = self.pending.len();
            if self.pending.len() > MAX_LINE_BYTES {
                return Err("worker output line exceeds the memory limit".into());
            }
            if !self.stdout_open {
                if self.pending.is_empty() {
                    return Ok(None);
                }
                let line = std::mem::take(&mut self.pending);
                return Ok(Some(String::from_utf8(line)?));
            }
            self.wait_event(true);
        }
    }

    #[cfg(any(feature = "worker-claude", feature = "worker-agy"))]
    /// Ends the run: waits for the worker to exit (within the deadline), stops the
    /// whole group and reports how it ended.
    pub(crate) fn finish(mut self) -> Finished {
        while self.exited_at.is_none() {
            self.wait_event(false);
        }
        let drain_until = Instant::now() + DRAIN_AFTER_EXIT;
        while self.stderr_open {
            let wait = drain_until.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(wait) {
                Ok(event) => self.apply(event),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&self.stderr);
        let text = text.trim();
        let stderr = if text.is_empty() {
            String::new()
        } else {
            format!(": {text}")
        };
        Finished {
            status: self.status,
            wait_error: self.wait_error.clone(),
            timed_out: self.timed_out,
            stderr,
        }
    }

    /// Waits for one event or for the relevant limit. With `for_output`, a worker that
    /// already exited gets only a short drain window before stdout counts as over.
    fn wait_event(&mut self, for_output: bool) {
        if self.exited_at.is_none() && Instant::now() >= self.deadline {
            self.timed_out = true;
            self.stop();
            return;
        }
        let limit = match self.exited_at {
            Some(at) if for_output => at + DRAIN_AFTER_EXIT,
            Some(_) => Instant::now(),
            None => self.deadline,
        };
        match self
            .events
            .recv_timeout(limit.saturating_duration_since(Instant::now()))
        {
            Ok(event) => self.apply(event),
            Err(RecvTimeoutError::Timeout) if self.exited_at.is_some() => {
                self.stdout_open = false;
            }
            Err(RecvTimeoutError::Timeout) => {
                self.timed_out = true;
                self.stop();
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.stdout_open = false;
                self.stderr_open = false;
                if self.exited_at.is_none() {
                    self.stop();
                }
            }
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Stdout(bytes) => self.pending.extend_from_slice(&bytes),
            Event::StdoutEnd => self.stdout_open = false,
            Event::Stderr(bytes) => {
                self.stderr.extend_from_slice(&bytes);
                let excess = self.stderr.len().saturating_sub(STDERR_TAIL_BYTES);
                self.stderr.drain(..excess);
            }
            Event::StderrEnd => self.stderr_open = false,
            Event::Exited(Ok(())) => self.reap(),
            Event::Exited(Err(error)) => {
                self.wait_error = Some(error);
                self.exited_at = Some(Instant::now());
                self.stdout_open = false;
            }
        }
    }

    /// The supervisor is a zombie here: its pid, and so the group id, is still
    /// reserved, so killing the group cannot hit an unrelated process.
    fn reap(&mut self) {
        kill_group_of(&self.child);
        self.record_wait();
    }

    fn record_wait(&mut self) {
        match self.child.wait() {
            Ok(status) => self.status = Some(status),
            Err(error) => self.wait_error = Some(format!("worker wait failed: {error}")),
        }
        self.exited_at = Some(Instant::now());
    }

    /// Kills the group while the supervisor is still unreaped, then waits for its exit.
    fn stop(&mut self) {
        kill_group_of(&self.child);
        let _ = self.child.kill();
        let limit = Instant::now() + DEADLINE_GRACE;
        while self.exited_at.is_none() {
            if Instant::now() >= limit {
                self.record_wait();
                break;
            }
            match self
                .events
                .recv_timeout(limit.saturating_duration_since(Instant::now()))
            {
                Ok(event) => self.apply(event),
                Err(_) => {
                    self.record_wait();
                }
            }
        }
        self.stdout_open = false;
    }
}

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
impl Drop for Supervised {
    fn drop(&mut self) {
        if self.exited_at.is_none() {
            self.stop();
        }
    }
}

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
fn forward(
    mut source: impl Read + Send + 'static,
    sender: Sender<Event>,
    data: fn(Vec<u8>) -> Event,
    end: Event,
) {
    thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match source.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send(data(buffer[..n].to_vec())).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = sender.send(end);
    });
}

/// Reports the supervisor's exit without reaping it, so the caller can still kill
/// its process group safely.
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
fn watch_exit(pid: u32, sender: Sender<Event>) {
    #[cfg(unix)]
    thread::spawn(move || {
        loop {
            // SAFETY: waitid only writes into the zeroed siginfo_t we own.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                let _ = sender.send(Event::Exited(Ok(())));
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                let _ = sender.send(Event::Exited(Err(format!("worker waitid failed: {error}"))));
                break;
            }
        }
    });
    #[cfg(not(unix))]
    let _ = (pid, sender);
}

#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
fn kill_group_of(child: &Child) {
    #[cfg(unix)]
    // SAFETY: plain syscall; the group id is the unreaped supervisor's pid.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Same name as `sandbox::POLICY_VAR`, also known to builds without workers.
const SANDBOX_POLICY_VAR: &str = "FALCON_SANDBOX";

pub(crate) fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    if args.len() < 3 {
        return Err("invalid supervisor arguments".into());
    }
    #[cfg(unix)]
    if unsafe { libc::getpgrp() != libc::getpid() } {
        return Err("supervisor requires an isolated process group".into());
    }
    let parent: u32 = args[0].parse()?;
    let timeout: u64 = args[1].parse()?;
    // A sandboxed worker starts inside the policy Falcon passed; the variable
    // itself never reaches the worker.
    #[cfg(any(
        feature = "worker-claude",
        feature = "worker-codex",
        feature = "worker-agy"
    ))]
    let policy = std::env::var(crate::sandbox::POLICY_VAR).ok();
    #[cfg(not(any(
        feature = "worker-claude",
        feature = "worker-codex",
        feature = "worker-agy"
    )))]
    let policy: Option<String> = None;
    let (mut command, temp, ruleset): (
        Command,
        Option<std::path::PathBuf>,
        Option<std::os::fd::OwnedFd>,
    ) = match policy {
        #[cfg(any(
            feature = "worker-claude",
            feature = "worker-codex",
            feature = "worker-agy"
        ))]
        Some(policy) => {
            let prepared =
                crate::sandbox::Policy::decode(&policy)?.command(&args[2], &args[3..])?;
            (prepared.command, prepared.temp, prepared.keep)
        }
        #[cfg(not(any(
            feature = "worker-claude",
            feature = "worker-codex",
            feature = "worker-agy"
        )))]
        Some(_) => unreachable!("no sandbox without command-line workers"),
        None => {
            let mut command = Command::new(&args[2]);
            command.args(&args[3..]);
            (command, None, None)
        }
    };
    let worker = command
        .env_remove(SANDBOX_POLICY_VAR)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    drop(ruleset);
    let cleanup = move || {
        if let Some(temp) = &temp {
            let _ = std::fs::remove_dir_all(temp);
        }
    };
    // Block on the worker exit in a thread, so a finished worker is noticed at once
    // while this loop only wakes up to check the parent and the timeout.
    let (sender, exits) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut worker = worker;
        let _ = sender.send(worker.wait());
    });
    let start = Instant::now();
    let limit = Duration::from_secs(timeout);
    loop {
        let wait = PARENT_CHECK.min(limit.saturating_sub(start.elapsed()));
        match exits.recv_timeout(wait) {
            Ok(status) => {
                cleanup();
                std::process::exit(status?.code().unwrap_or(1))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("worker wait failed".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        #[cfg(unix)]
        let parent_gone = unsafe { libc::getppid() } as u32 != parent;
        #[cfg(not(unix))]
        let parent_gone = false;
        if parent_gone || start.elapsed() >= limit {
            cleanup();
            #[cfg(unix)]
            // SAFETY: the check above guarantees this group is the supervisor's own.
            unsafe {
                libc::kill(-libc::getpgrp(), libc::SIGKILL);
            }
            return Err("worker timed out or parent stopped".into());
        }
    }
}

#[cfg(all(test, unix, feature = "worker-claude"))]
mod tests {
    use super::*;

    #[test]
    fn wait_failure_is_terminal_and_names_the_error() {
        let child = Command::new("true").spawn().unwrap();
        let mut status = 0;
        // SAFETY: this test owns the child and provides valid status storage.
        assert_eq!(
            unsafe { libc::waitpid(child.id() as i32, &mut status, 0) },
            child.id() as i32
        );
        let (_sender, events) = mpsc::channel();
        let mut worker = Supervised {
            child,
            events,
            deadline: Instant::now() + Duration::from_secs(1),
            exited_at: None,
            status: None,
            wait_error: None,
            scanned: 0,
            stdout_open: true,
            stderr_open: false,
            pending: Vec::new(),
            stderr: Vec::new(),
            timed_out: false,
        };
        worker.record_wait();
        assert!(worker.exited_at.is_some());
        assert!(
            worker
                .next_line()
                .unwrap_err()
                .to_string()
                .contains("worker wait failed")
        );
    }
}
