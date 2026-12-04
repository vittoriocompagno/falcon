use super::{Login, Result, WORKERS, executable_on_path, is_executable, login_status, show_login};
use crate::{core, queue};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};
use toml::{Table, Value};

pub(crate) fn doctor(root: &Path) -> Result<()> {
    let text = match fs::read_to_string(root.join("falcon.toml")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            println!("Missing: falcon.toml. Run `falcon init` in a new directory.");
            return Err("setup is incomplete".into());
        }
        Err(error) => return Err(error.into()),
    };
    let config: Table = toml::from_str(&text).map_err(|error| {
        let span = error.span().unwrap_or_default();
        format!("invalid TOML in falcon.toml near byte {}", span.start)
    })?;
    let runtime = core::load_config(root).map_err(|error| {
        if error.is::<toml::de::Error>() {
            "invalid core settings in falcon.toml (check database, agents_dir, mcp and thresholds)"
                .into()
        } else {
            error
        }
    })?;
    let mut healthy = check_agents(root, &root.join(runtime.agents_dir))?;
    healthy &= check_optional(root, &config);
    #[cfg(feature = "plane")]
    if !crate::delegation::check_config(&text) {
        println!("Invalid: [plane] settings. Both delegation limits must be positive integers.");
        healthy = false;
    }
    report_thresholds(&config);
    if healthy {
        println!("Core setup checks passed.");
        Ok(())
    } else {
        Err("setup needs attention".into())
    }
}

fn check_agents(root: &Path, agents_dir: &Path) -> Result<bool> {
    let mut names = BTreeSet::new();
    if agents_dir.is_dir() {
        for entry in fs::read_dir(agents_dir)? {
            let entry = entry?;
            if entry.path().is_dir() {
                names.insert(entry.file_name());
            }
        }
    }
    if names.is_empty() {
        println!("Missing: agent directories in {}.", agents_dir.display());
        return Ok(false);
    }

    let mut healthy = true;
    let mut logins = BTreeMap::new();
    let mut custom = BTreeSet::new();
    for name in names {
        let name = name.to_string_lossy();
        let agent = match core::checked_agent(root, &name) {
            Ok(agent) => agent,
            Err(error) => {
                if error.is::<toml::de::Error>() {
                    println!("Invalid: {name}/agent.toml. Check the TOML and required fields.");
                } else {
                    println!("Invalid agent {name}: {error}");
                }
                healthy = false;
                continue;
            }
        };
        for spec in agent.chain() {
            let command = match spec.worker.as_str() {
                #[cfg(feature = "worker-agy")]
                "agy" => spec.binary.as_deref(),
                _ => spec.command.as_deref(),
            };
            if let Some(command) = command.filter(|path| *path != Path::new(&spec.worker))
                && matches!(spec.worker.as_str(), "claude" | "codex" | "agy")
            {
                if custom.insert((spec.worker.clone(), command.to_path_buf())) {
                    let available = if command.is_absolute() {
                        is_executable(command)
                    } else if command.parent() == Some(Path::new("")) {
                        command.to_str().is_some_and(executable_on_path)
                    } else {
                        println!(
                            "{}: relative custom executable, verify it in the worker directory.",
                            spec.worker
                        );
                        continue;
                    };
                    if available {
                        println!(
                            "{}: custom executable present. Verify its login manually.",
                            spec.worker
                        );
                    } else {
                        println!("Missing: custom executable for {}.", spec.worker);
                        healthy = false;
                    }
                }
                continue;
            }
            match spec.worker.as_str() {
                "fake" => {}
                "loop" => {
                    // Loop secrets may come from an external wrapper or [twig].
                    // The configuration check never resolves those secrets.
                    println!("loop: verify the API key with your configured secret provider.");
                }
                _ => {
                    let Some(worker) = WORKERS.iter().find(|worker| worker.name == spec.worker)
                    else {
                        continue;
                    };
                    let status = *logins.entry(worker.name).or_insert_with(|| {
                        let status = login_status(root, worker);
                        show_login(worker, status);
                        status
                    });
                    healthy &= !matches!(status, Login::Missing | Login::Failed);
                }
            }
        }
    }
    Ok(healthy)
}

fn check_optional(root: &Path, config: &Table) -> bool {
    let _ = root;
    let mut healthy = true;
    for (name, built) in [
        ("telegram", cfg!(feature = "telegram")),
        ("twig", cfg!(feature = "twig")),
        ("websearch", cfg!(feature = "websearch")),
        ("loop_worker", cfg!(feature = "worker-loop")),
        ("plane", cfg!(feature = "plane")),
        ("channels", cfg!(feature = "plane")),
        ("tables", cfg!(feature = "tables")),
        ("sites", cfg!(feature = "sites")),
    ] {
        if config.contains_key(name) && !built {
            println!("Unavailable: [{name}] is configured but its feature was not built.");
            healthy = false;
        }
    }
    #[cfg(feature = "telegram")]
    if config.contains_key("telegram") {
        if let Err(error) = crate::telegram::check_config(root) {
            if error.is::<toml::de::Error>() {
                println!("Invalid: [telegram] settings.");
            } else {
                println!("Invalid: {error}");
            }
            healthy = false;
        } else if std::env::var_os("FALCON_TELEGRAM_TOKEN").is_none_or(|value| value.is_empty()) {
            println!("Telegram token not injected for this process. Start the bot with keytwig.");
            if !executable_on_path("keytwig") {
                println!("Missing: keytwig for Telegram. See docs/first-run.md.");
                healthy = false;
            }
        }
    }
    if cfg!(feature = "twig") {
        let twig = config.get("twig");
        for (service, field) in [
            ("memtwig", "memtwig_command"),
            ("keytwig", "keytwig_command"),
        ] {
            if twig
                .and_then(|table| table.get(service))
                .and_then(Value::as_bool)
                == Some(false)
            {
                continue;
            }
            let command = twig
                .and_then(|table| table.get(field))
                .and_then(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get(0).and_then(Value::as_str))
                })
                .unwrap_or(service);
            let available = if Path::new(command).is_absolute() {
                is_executable(Path::new(command))
            } else {
                executable_on_path(command)
            };
            if !available {
                println!("Missing: {service} executable. See docs/first-run.md.");
                healthy &= twig.is_none();
            }
        }
    }
    #[cfg(feature = "websearch")]
    {
        healthy &= check_search(root, config);
    }
    healthy
}

#[cfg(feature = "websearch")]
fn check_search(root: &Path, config: &Table) -> bool {
    use std::time::Duration;

    let search = config.get("websearch");
    let mcp = config.get("mcp").and_then(Value::as_bool) == Some(true);
    if search.is_none() && !mcp && !root.join("searxng/compose.yaml").is_file() {
        return true;
    }
    let endpoint = search.and_then(|table| table.get("searxng_url"));
    if endpoint.is_some_and(|value| !value.is_str()) {
        println!("Invalid: websearch.searxng_url must be a string.");
        return false;
    }
    if endpoint.is_none()
        && search
            .and_then(|t| t.get("provider"))
            .and_then(Value::as_str)
            == Some("tavily")
    {
        println!("Tavily: verify its key with your configured secret provider.");
        return true;
    }
    let default = crate::websearch::default_searxng_url();
    let Ok(mut url) = reqwest::Url::parse(endpoint.and_then(Value::as_str).unwrap_or(&default))
    else {
        println!("Invalid: websearch.searxng_url.");
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        println!("Invalid: use an HTTP(S) SearXNG URL without embedded credentials.");
        return false;
    }
    // A diagnostic must not turn a configured URL into a remote network request.
    match url.host_str() {
        Some("localhost") => {
            if url.set_host(Some("127.0.0.1")).is_err() {
                return false;
            }
        }
        Some("127.0.0.1" | "[::1]") => {}
        _ => {
            println!("SearXNG: remote endpoint configured. Check it from your network.");
            return true;
        }
    }
    let path = format!("{}/healthz", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    let healthy = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .and_then(|client| client.get(url).send())
        .is_ok_and(|response| response.status().is_success());
    if healthy {
        println!("SearXNG: local health check passed.");
    } else {
        println!("Missing: SearXNG local health check failed. See docs/first-run.md.");
    }
    healthy
}

fn report_thresholds(config: &Table) {
    let report = |key: &str, recommended: Value| {
        let actual = key
            .split('.')
            .try_fold(None, |table: Option<&Value>, part| {
                match table {
                    Some(table) => table.get(part),
                    None => config.get(part),
                }
                .map(Some)
            })
            .flatten();
        report_threshold(key, actual, recommended);
    };
    report(
        "worker_timeout_seconds",
        Value::from(core::default_timeout() as i64),
    );
    report(
        "mcp_output_cap_tokens",
        Value::from(core::DEFAULT_MCP_OUTPUT_CAP_TOKENS as i64),
    );
    report("lease_seconds", Value::from(queue::default_lease() as i64));
    report(
        "max_attempts",
        Value::from(queue::default_attempts() as i64),
    );
    #[cfg(feature = "plane")]
    {
        report(
            "plane.max_delegation_depth",
            Value::from(crate::delegation::default_max_depth()),
        );
        report(
            "plane.max_delegations_per_task",
            Value::from(crate::delegation::default_max_delegations()),
        );
        if let Some(channels) = config.get("channels").and_then(Value::as_table) {
            for (name, channel) in channels {
                report_threshold(
                    &format!("channels.{name}.max_turns_per_message"),
                    channel.get("max_turns_per_message"),
                    Value::from(crate::channels::default_max_turns()),
                );
            }
        }
    }
    #[cfg(feature = "tables")]
    {
        report(
            "tables.max_tables",
            Value::from(crate::tables::default_max_tables()),
        );
        report(
            "tables.max_rows",
            Value::from(crate::tables::default_max_rows()),
        );
    }
    #[cfg(feature = "sites")]
    {
        report(
            "sites.max_files",
            Value::from(crate::sites::default_max_files() as i64),
        );
        report(
            "sites.max_bytes",
            Value::from(crate::sites::default_max_bytes() as i64),
        );
    }
    #[cfg(feature = "worker-loop")]
    {
        report(
            "loop_worker.idle_seconds",
            Value::from(crate::worker_loop::default_idle() as i64),
        );
        report(
            "loop_worker.max_response_bytes",
            Value::from(crate::worker_loop::default_response_bytes() as i64),
        );
        for key in ["loop_worker.idle_tokens", "loop_worker.history_max_tokens"] {
            report(key, Value::from(crate::worker_loop::default_tokens()));
        }
    }
    #[cfg(feature = "telegram")]
    {
        let (parallel, factor, minimum) = crate::telegram::recommended_thresholds();
        report("telegram.max_parallel_turns", Value::from(parallel as i64));
        report("telegram.spend_alert_factor", Value::from(factor));
        report(
            "telegram.spend_alert_min_tokens",
            Value::from(minimum as i64),
        );
    }
    #[cfg(feature = "twig")]
    {
        report(
            "twig.context_tokens",
            Value::from(crate::twig::default_context_tokens() as i64),
        );
        report(
            "twig.context_results",
            Value::from(crate::twig::default_context_results() as i64),
        );
        report(
            "twig.memtwig_timeout_seconds",
            Value::from(crate::twig::default_memtwig_timeout() as i64),
        );
    }
    if let Some(sandbox) = config.get("sandbox") {
        if sandbox.get("mode").and_then(Value::as_str) == Some("off") {
            println!("Changed: sandbox.mode = off (recommended: auto)");
        }
        for key in ["read", "write"] {
            if let Some(paths) = sandbox.get(key).and_then(Value::as_array)
                && !paths.is_empty()
            {
                println!(
                    "Changed: sandbox.{key} has {} extra entries (recommended: none)",
                    paths.len()
                );
            }
        }
    }
}

fn report_threshold(key: &str, actual: Option<&Value>, recommended: Value) {
    if let Some(actual) = actual {
        match (actual, &recommended) {
            (Value::Integer(_), Value::Integer(_)) | (Value::Float(_), Value::Float(_)) => {
                if *actual != recommended {
                    println!("Changed: {key} = {actual} (recommended: {recommended})");
                }
            }
            (Value::Integer(actual), Value::Float(recommended)) => {
                if *actual as f64 != *recommended {
                    println!("Changed: {key} = {actual} (recommended: {recommended})");
                }
            }
            _ => println!("Invalid: {key} must be a number (recommended: {recommended})"),
        }
    }
}
