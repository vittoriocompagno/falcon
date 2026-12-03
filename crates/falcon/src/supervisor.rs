#[cfg(all(
    unix,
    any(
        feature = "worker-claude",
        feature = "worker-codex",
        feature = "worker-agy"
    )
))]
use std::os::unix::process::CommandExt;
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
use std::path::Path;
#[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
use std::process::Child;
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
pub(crate) fn command(program: &Path, timeout: u64) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__supervise")
        .arg(std::process::id().to_string())
        .arg(timeout.to_string())
        .arg(program);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

#[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
pub(crate) fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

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
    let mut worker = Command::new(&args[2])
        .args(&args[3..])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = worker.try_wait()? {
            std::process::exit(status.code().unwrap_or(1));
        }
        #[cfg(unix)]
        let parent_gone = unsafe { libc::getppid() } as u32 != parent;
        #[cfg(not(unix))]
        let parent_gone = false;
        if parent_gone || start.elapsed() >= Duration::from_secs(timeout) {
            #[cfg(unix)]
            unsafe {
                libc::kill(-libc::getpgrp(), libc::SIGKILL);
            }
            let _ = worker.kill();
            let _ = worker.wait();
            return Err("worker timed out or parent stopped".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}
