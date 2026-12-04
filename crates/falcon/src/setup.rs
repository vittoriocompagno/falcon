use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    path::Path,
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const TEAM: [(&str, &str); 3] = [
    (
        "assistant",
        "Help the user with everyday tasks. Keep answers concise.",
    ),
    (
        "researcher",
        "Research questions and distinguish evidence from assumptions.",
    ),
    (
        "coder",
        "Implement requested code changes and verify them with tests.",
    ),
];

struct Worker {
    name: &'static str,
    model: &'static str,
    built: bool,
    auth: &'static [&'static str],
    login: &'static str,
}

const WORKERS: [Worker; 4] = [
    Worker {
        name: "claude",
        model: "sonnet",
        built: cfg!(feature = "worker-claude"),
        auth: &["auth", "status"],
        login: "claude auth login",
    },
    Worker {
        name: "codex",
        model: "gpt-5.4",
        built: cfg!(feature = "worker-codex"),
        auth: &["login", "status"],
        login: "codex login",
    },
    Worker {
        name: "agy",
        model: "default",
        built: cfg!(feature = "worker-agy"),
        auth: &[],
        login: "agy",
    },
    Worker {
        name: "fake",
        model: "fixture-model",
        built: cfg!(feature = "worker-fake"),
        auth: &[],
        login: "",
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Login {
    Missing,
    Unverified,
    SignedIn,
    Failed,
}

fn login_status(root: &Path, worker: &Worker) -> Login {
    if !executable_on_path(worker.name) {
        return Login::Missing;
    }
    if worker.auth.is_empty() {
        return Login::Unverified;
    }
    #[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
    if probe_login(root, worker) {
        return Login::SignedIn;
    }
    let _ = root;
    Login::Failed
}

#[cfg(any(feature = "worker-claude", feature = "worker-codex"))]
fn probe_login(root: &Path, worker: &Worker) -> bool {
    use std::process::Stdio;

    let Ok(mut command) = crate::supervisor::command(Path::new(worker.name), 5, None) else {
        return false;
    };
    // These are local subscription checks. Keep Falcon's and providers' API keys
    // out of the child and discard any account details the CLI prints.
    configure_environment(&mut command, None);
    command
        .args(worker.auth)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

fn configure_environment(command: &mut Command, tool_prefix: Option<&str>) {
    command.env_clear();
    for key in [
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(prefix) = tool_prefix {
        command.envs(
            env::vars_os()
                .filter(|(key, _)| key.to_str().is_some_and(|key| key.starts_with(prefix))),
        );
    }
}

fn executable_on_path(name: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| is_executable(&dir.join(name))))
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        metadata.is_file()
    })
}

fn show_login(worker: &Worker, status: Login) {
    let name = worker.name;
    match status {
        Login::Missing => println!("Missing: {name} executable on PATH."),
        Login::Unverified => println!(
            "{name}: verify login manually by opening `{0}`.",
            worker.login
        ),
        Login::SignedIn => println!("{name}: CLI reports signed in."),
        Login::Failed => println!(
            "{name}: login check failed. Sign in with `{0}` and retry.",
            worker.login
        ),
    }
}

fn ask(question: &str) -> Result<String> {
    print!("{question}: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().into())
}

pub(crate) fn init(root: &Path, args: &[String]) -> Result<()> {
    let install = match args {
        [] => false,
        [flag] if flag == "--install-deps" => true,
        _ => return Err("usage: falcon init [--install-deps]".into()),
    };
    for name in ["falcon.toml", "agents", "falcon.db"] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(_) => {
                return Err(format!("{name} already exists. Run init in a new directory.").into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    if install && !cfg!(all(feature = "twig", feature = "websearch")) {
        return Err("--install-deps requires the twig and websearch features".into());
    }

    println!("Starter team: assistant, researcher, coder.");
    let mut ready = Vec::new();
    for worker in WORKERS.iter().filter(|worker| worker.built) {
        if worker.name == "fake" {
            println!("fake: offline demo, with fixed replies.");
            ready.push(worker);
            continue;
        }
        let status = login_status(root, worker);
        show_login(worker, status);
        if status == Login::SignedIn {
            ready.push(worker);
        }
    }
    let default = ready
        .first()
        .ok_or("no signed-in setup worker. Sign in to Claude or Codex, or build worker-fake for the offline demo.")?;
    let names = ready.iter().map(|worker| worker.name).collect::<Vec<_>>();
    let choice = ask(&format!("Worker ({}) [{}]", names.join(", "), default.name))?;
    let worker = if choice.is_empty() {
        default
    } else {
        ready
            .iter()
            .find(|worker| worker.name == choice)
            .ok_or("choose a worker from the list")?
    };
    let model = if worker.name == "fake" {
        worker.model.into()
    } else {
        let model = ask(&format!("Model [{}]", worker.model))?;
        if model.is_empty() {
            worker.model.into()
        } else {
            model
        }
    };

    let telegram = if cfg!(feature = "telegram") {
        telegram_guide();
        let id = ask("Your Telegram user ID for a private chat [Enter to skip]")?;
        if id.is_empty() {
            None
        } else {
            let id: i64 = id
                .parse()
                .map_err(|_| "Telegram user ID must be a positive integer")?;
            if id < 1 {
                return Err("Telegram user ID must be a positive integer".into());
            }
            Some(id)
        }
    } else {
        None
    };

    if install {
        install::dependencies(root)?;
    }
    if cfg!(feature = "twig") {
        for name in ["memtwig", "keytwig"] {
            if !executable_on_path(name) {
                println!("Missing: {name}. See docs/first-run.md for setup.");
            }
        }
    }
    write_setup(root, worker, &model, telegram)?;
    println!("Created falcon.toml and agents/. Try `falcon run --agent assistant \"hello\"`.");
    if telegram.is_some() {
        println!(
            "Start Telegram with `keytwig run -k FALCON_TELEGRAM_TOKEN=FALCON_TELEGRAM_BOT_TOKEN -- falcon telegram`."
        );
    }
    Ok(())
}

fn telegram_guide() {
    println!("Telegram (optional):");
    println!("  1. In Telegram, open @BotFather, send /newbot and follow its prompts.");
    println!(
        "  2. Run `keytwig init` if needed. Run `keytwig set FALCON_TELEGRAM_BOT_TOKEN` and paste the token only at its hidden prompt."
    );
    println!(
        "  3. Open the bot's private chat and press Start. Use your numeric Telegram user ID below."
    );
    println!("     See docs/first-run.md for retrieving the ID without printing the token.");
}

fn write_setup(root: &Path, worker: &Worker, model: &str, telegram: Option<i64>) -> Result<()> {
    use toml::{Table, Value};

    let agents = root.join("agents");
    // Reserve the directory for this init, including when two inits race.
    fs::create_dir(&agents)?;
    let result = (|| {
        let mcp = cfg!(feature = "mcp") && matches!(worker.name, "claude" | "codex");
        let mut config = Table::from_iter([
            ("database".into(), Value::from("falcon.db")),
            ("agents_dir".into(), Value::from("agents")),
            ("mcp".into(), Value::from(mcp)),
        ]);
        if cfg!(feature = "twig") && worker.name != "fake" {
            let memtwig = executable_on_path("memtwig");
            let keytwig = executable_on_path("keytwig");
            if memtwig || keytwig {
                config.insert(
                    "twig".into(),
                    Value::Table(Table::from_iter([
                        ("memtwig".into(), Value::from(memtwig)),
                        ("keytwig".into(), Value::from(keytwig)),
                    ])),
                );
            }
        }
        if let Some(id) = telegram {
            let topic = Table::from_iter([
                ("chat_id".into(), Value::from(id)),
                ("agent".into(), Value::from("assistant")),
            ]);
            config.insert(
                "telegram".into(),
                Value::Table(Table::from_iter([
                    ("allowed_users".into(), Value::Array(vec![Value::from(id)])),
                    ("topics".into(), Value::Array(vec![Value::Table(topic)])),
                ])),
            );
        }
        for (name, instructions) in TEAM {
            let directory = agents.join(name);
            fs::create_dir(&directory)?;
            fs::write(directory.join("AGENTS.md"), format!("{instructions}\n"))?;
            let mut agent = Table::from_iter([
                ("worker".into(), Value::from(worker.name)),
                ("model".into(), Value::from(model)),
            ]);
            if worker.name == "fake" {
                agent.insert("response_file".into(), Value::from("response.toml"));
                fs::write(
                    directory.join("response.toml"),
                    "response = 'Hello from Falcon (offline demo)'\ninput = 1\ncache_read = 0\ncache_write = 0\noutput = 1\n",
                )?;
            }
            fs::write(directory.join("agent.toml"), toml::to_string(&agent)?)?;
        }
        let staged = agents.join(".falcon.toml");
        fs::write(&staged, toml::to_string(&config)?)?;
        // Publish the completed config last. A concurrent file is never replaced.
        fs::hard_link(&staged, root.join("falcon.toml"))?;
        if let Err(error) = fs::remove_file(staged) {
            eprintln!("falcon: could not remove staged configuration: {error}");
        }
        Ok(())
    })();
    if result.is_err()
        && let Err(error) = fs::remove_dir_all(agents)
    {
        eprintln!("falcon: could not clean up incomplete setup: {error}");
    }
    result
}

mod doctor;
mod install;
pub(crate) use doctor::doctor;
