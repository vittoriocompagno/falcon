#[cfg(feature = "core")]
mod core;
#[cfg(feature = "core")]
mod queue;
#[cfg(feature = "worker-fake")]
mod worker_fake;

fn main() {
    if let Err(error) = execute() {
        eprintln!("falcon: {error}");
        std::process::exit(1);
    }
}

fn execute() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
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
        [cmd, flag, agent, prompt] if cmd == "enqueue" && flag == "--agent" => {
            println!(
                "{}",
                queue::enqueue(std::path::Path::new("."), agent, prompt)?
            );
            Ok(())
        }
        #[cfg(feature = "core")]
        [cmd] if cmd == "daemon" => queue::daemon(std::path::Path::new(".")),
        #[cfg(feature = "core")]
        [cmd] if cmd == "status" => {
            print!("{}", queue::status(std::path::Path::new("."))?);
            Ok(())
        }
        _ => Err("usage: falcon --version | falcon run --agent <name> <prompt>".into()),
    }
}
