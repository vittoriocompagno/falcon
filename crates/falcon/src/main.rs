#[cfg(feature = "mcp")]
mod approvals;
#[cfg(feature = "plane")]
mod channels;
#[cfg(feature = "core")]
mod core;
#[cfg(feature = "plane")]
mod delegation;
#[cfg(feature = "mcp")]
mod mcp;
#[cfg(all(
    feature = "mcp",
    any(
        feature = "worker-claude",
        feature = "worker-codex",
        feature = "worker-agy"
    )
))]
mod mcp_broker;
#[cfg(feature = "core")]
mod queue;
#[cfg(feature = "core")]
mod routines;
#[cfg(any(
    feature = "worker-claude",
    feature = "worker-codex",
    feature = "worker-agy"
))]
mod sandbox;
#[cfg(feature = "core")]
mod setup;
#[cfg(feature = "sites")]
mod sites;
#[cfg(feature = "core")]
mod supervisor;
#[cfg(feature = "tables")]
mod tables;
#[cfg(feature = "telegram")]
mod telegram;
#[cfg(feature = "telegram")]
mod telegram_progress;
#[cfg(feature = "core")]
mod tokens;
#[cfg(feature = "twig")]
mod twig;
#[cfg(feature = "websearch")]
mod websearch;
#[cfg(feature = "worker-agy")]
mod worker_agy;
#[cfg(feature = "worker-claude")]
mod worker_claude;
#[cfg(feature = "worker-codex")]
mod worker_codex;
#[cfg(feature = "worker-fake")]
mod worker_fake;
#[cfg(feature = "worker-loop")]
mod worker_loop;

fn main() {
    if let Err(error) = execute() {
        eprintln!("falcon: {error}");
        std::process::exit(1);
    }
}

fn execute() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(feature = "core", unix))]
    {
        // SAFETY: restore the standard disposition before spawning any threads.
        if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(format!(
                "restoring SIGCHLD failed: {}",
                std::io::Error::last_os_error()
            )
            .into());
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "core")]
    match args.as_slice() {
        [cmd, rest @ ..] if cmd == "init" => return setup::init(std::path::Path::new("."), rest),
        [cmd] if cmd == "doctor" => return setup::doctor(std::path::Path::new(".")),
        _ => {}
    }
    // Before any thread starts: secrets from keytwig, so the loop key can be one of them.
    #[cfg(feature = "twig")]
    twig::prepare(std::path::Path::new("."))?;
    // Before any thread starts: no command-line worker may inherit the loop API key.
    #[cfg(feature = "worker-loop")]
    worker_loop::capture_key(std::path::Path::new("."));
    match args.as_slice() {
        #[cfg(feature = "core")]
        [cmd, rest @ ..] if cmd == "__supervise" => supervisor::run(rest),
        #[cfg(feature = "mcp")]
        [cmd, rest @ ..] if cmd == "__mcp" => mcp::run(rest),
        #[cfg(all(
            feature = "mcp",
            any(
                feature = "worker-claude",
                feature = "worker-codex",
                feature = "worker-agy"
            )
        ))]
        [cmd, rest @ ..] if cmd == "__mcp-relay" => mcp_broker::relay(rest),
        [arg] if arg == "--version" || arg == "-V" => {
            println!("falcon {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        #[cfg(feature = "core")]
        [run, flag, agent, prompt] if run == "run" && flag == "--agent" => {
            let response = core::run(std::path::Path::new("."), agent, prompt)?;
            println!("{response}");
            Ok(())
        }
        #[cfg(feature = "core")]
        [command, rest @ ..] if command == "tokens" => {
            print!("{}", tokens::report(std::path::Path::new("."), rest)?);
            Ok(())
        }
        #[cfg(feature = "core")]
        [cmd, flag, agent, prompt] if cmd == "enqueue" && flag == "--agent" => {
            println!(
                "{}",
                queue::enqueue(std::path::Path::new("."), agent, prompt)?
            );
            Ok(())
        }
        #[cfg(feature = "worker-loop")]
        [cmd] if cmd == "compact" => worker_loop::compact(std::path::Path::new(".")),
        #[cfg(feature = "telegram")]
        [cmd, rest @ ..] if cmd == "telegram" => telegram::main(std::path::Path::new("."), rest),
        #[cfg(feature = "mcp")]
        [cmd, rest @ ..] if matches!(cmd.as_str(), "approvals" | "approve" | "deny") => {
            print!(
                "{}",
                approvals::command(std::path::Path::new("."), cmd, rest)?
            );
            Ok(())
        }
        #[cfg(feature = "plane")]
        [cmd, rest @ ..] if cmd == "channel" => {
            print!("{}", channels::command(std::path::Path::new("."), rest)?);
            Ok(())
        }
        #[cfg(feature = "core")]
        [cmd] if cmd == "daemon" => queue::daemon(std::path::Path::new(".")),
        #[cfg(feature = "core")]
        [cmd] if cmd == "status" => {
            print!("{}", queue::status(std::path::Path::new("."))?);
            Ok(())
        }
        _ => Err("usage: falcon --version | falcon init [--install-deps] | falcon doctor | falcon run --agent <name> <prompt>".into()),
    }
}
