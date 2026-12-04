#![cfg(all(unix, feature = "core"))]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

fn falcon(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
    command.current_dir(root).env_clear();
    command
}

fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn run_init(root: &Path, answers: &str) -> Output {
    let mut child = falcon(root)
        .arg("init")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(answers.as_bytes());
    child.wait_with_output().unwrap()
}

#[cfg(feature = "worker-fake")]
#[test]
fn init_builds_a_team_that_runs_offline_in_a_clean_directory() {
    let root = tempdir().unwrap();
    let guide = ok(run_init(root.path(), "\n\n"));
    assert!(guide.contains("falcon run --agent assistant"));
    for agent in ["assistant", "researcher", "coder"] {
        let response = ok(falcon(root.path())
            .args(["run", "--agent", agent, "hello"])
            .output()
            .unwrap());
        assert!(response.contains("Falcon"));
    }
    let config = fs::read(root.path().join("falcon.toml")).unwrap();
    let again = run_init(root.path(), "\n\n");
    assert!(!again.status.success());
    assert_eq!(fs::read(root.path().join("falcon.toml")).unwrap(), config);
}

#[test]
fn doctor_reports_missing_config_without_creating_state() {
    let root = tempdir().unwrap();
    let output = falcon(root.path()).arg("doctor").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Missing: falcon.toml"));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[cfg(feature = "worker-fake")]
#[test]
fn doctor_reports_changed_thresholds_without_printing_config_values_that_are_secrets() {
    let root = tempdir().unwrap();
    ok(run_init(root.path(), "\n\n"));
    let clean = ok(falcon(root.path()).arg("doctor").output().unwrap());
    assert!(!clean.contains("Changed:"));
    let path = root.path().join("falcon.toml");
    let mut config = fs::read_to_string(&path).unwrap();
    config.push_str("\nworker_timeout_seconds = 42\nmcp_output_cap_tokens = 4096\n");
    config.push_str("unrecognized_example = 'private-test-value'\n");
    fs::write(&path, &config).unwrap();
    let report = ok(falcon(root.path()).arg("doctor").output().unwrap());
    assert!(report.contains("worker_timeout_seconds = 42 (recommended: 120)"));
    assert!(report.contains("mcp_output_cap_tokens = 4096 (recommended: 8000)"));
    assert!(!report.contains("private-test-value"));
    assert_eq!(fs::read_to_string(path).unwrap(), config);
    assert!(!root.path().join("falcon.db").exists());
}

#[cfg(all(feature = "worker-fake", feature = "twig", feature = "websearch"))]
#[test]
fn init_can_install_dependencies_with_explicit_opt_in() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["brew", "docker"] {
        let path = bin.join(tool);
        fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" > {tool}.args\n"),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = falcon(root.path())
        .args(["init", "--install-deps"])
        .env("PATH", &bin)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    ok(output);
    assert_eq!(
        fs::read_to_string(root.path().join("brew.args"))
            .unwrap()
            .trim(),
        "install memtwig/tap/memtwig memtwig/tap/keytwig"
    );
    let docker = fs::read_to_string(root.path().join("docker.args")).unwrap();
    assert!(docker.starts_with("compose --file "));
    assert!(docker.trim_end().ends_with(" up -d"));
    let compose = fs::read_to_string(root.path().join("searxng/compose.yaml")).unwrap();
    assert!(compose.contains("127.0.0.1:8888:8080"));
    let image = compose
        .lines()
        .find(|line| line.trim_start().starts_with("image:"))
        .unwrap();
    let digest = image
        .split_once("@sha256:")
        .expect("SearXNG must be pinned")
        .1;
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let settings = fs::read_to_string(root.path().join("searxng/settings.yml")).unwrap();
    assert!(settings.contains("formats: [html, json]"));
}

#[cfg(all(feature = "worker-fake", feature = "websearch"))]
#[test]
fn doctor_checks_local_searxng_health_without_running_a_search() {
    use std::{net::TcpListener, thread};

    let root = tempdir().unwrap();
    ok(run_init(root.path(), "\n\n"));
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = root.path().join("falcon.toml");
    let mut file = fs::OpenOptions::new().append(true).open(config).unwrap();
    writeln!(
        file,
        "\n[websearch]\nsearxng_url = 'http://{}'",
        server.local_addr().unwrap()
    )
    .unwrap();
    let responder = thread::spawn(move || {
        for response in [
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK".as_slice(),
        ] {
            let (mut client, _) = server.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut client);
            let mut request = String::new();
            std::io::BufRead::read_line(&mut reader, &mut request).unwrap();
            assert!(request.starts_with("GET /healthz "));
            client.write_all(response).unwrap();
        }
    });
    let output = falcon(root.path()).arg("doctor").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Missing: SearXNG"));
    let report = ok(falcon(root.path()).arg("doctor").output().unwrap());
    assert!(report.contains("SearXNG: local health check passed"));
    responder.join().unwrap();
}

#[cfg(all(
    feature = "worker-fake",
    feature = "worker-claude",
    feature = "telegram"
))]
#[test]
fn init_uses_cli_login_status_and_writes_telegram_routing_without_a_token() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let claude = bin.join("claude");
    fs::write(
        &claude,
        "#!/bin/sh\n[ \"$*\" = 'auth status' ] || exit 1\n[ -z \"$FALCON_TELEGRAM_TOKEN\" ] || exit 1\n\nprintf 'private-account-detail\\n'\n",
    )
    .unwrap();
    fs::set_permissions(claude, fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = falcon(root.path())
        .arg("init")
        .env("PATH", &bin)
        .env("FALCON_TELEGRAM_TOKEN", "test-token-do-not-log")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\n\n123456\n")
        .unwrap();
    let report = ok(child.wait_with_output().unwrap());
    assert!(report.contains("claude: CLI reports signed in"));
    assert!(!report.contains("private-account-detail"));
    assert!(!report.contains("test-token-do-not-log"));
    let config = fs::read_to_string(root.path().join("falcon.toml")).unwrap();
    assert!(config.contains("allowed_users = [123456]"));
    assert!(config.contains("chat_id = 123456"));
    assert!(!config.contains("test-token-do-not-log"));
    assert!(
        fs::read_to_string(root.path().join("agents/assistant/agent.toml"))
            .unwrap()
            .contains("claude")
    );
}

#[cfg(all(
    feature = "worker-fake",
    feature = "plane",
    feature = "tables",
    feature = "sites",
    feature = "worker-loop"
))]
#[test]
fn doctor_reports_changed_limits_and_sandbox_access() {
    let root = tempdir().unwrap();
    ok(run_init(root.path(), "\n\n"));
    let path = root.path().join("falcon.toml");
    let base = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{base}\n[plane]\nmax_delegation_depth = 3\nmax_delegations_per_task = 5\n[tables]\nmax_tables = 100\nmax_rows = 10000\n[channels.\"ops.eu\"]\nlead = 'assistant'\nmax_turns_per_message = 10\n[sites]\nmax_files = 1000\nmax_bytes = 26214400\n[loop_worker]\nmax_response_bytes = 1048576\n[sandbox]\nread = []\nwrite = []\n")).unwrap();
    let defaults = ok(falcon(root.path()).arg("doctor").output().unwrap());
    assert!(!defaults.contains("Changed:"));
    fs::write(&path, format!("{base}\n[plane]\nmax_delegation_depth = 50\nmax_delegations_per_task = 500\n[tables]\nmax_tables = 200\nmax_rows = 99999\n[channels.\"ops.eu\"]\nlead = 'assistant'\nmax_turns_per_message = 500\n[sites]\nmax_files = 99999\nmax_bytes = 777\n[loop_worker]\nmax_response_bytes = 222\n[sandbox]\nread = ['/private-test-path']\nwrite = ['/another-private-path']\n")).unwrap();
    let output = ok(falcon(root.path()).arg("doctor").output().unwrap());
    for line in [
        "Changed: plane.max_delegation_depth = 50 (recommended: 3)",
        "Changed: plane.max_delegations_per_task = 500 (recommended: 5)",
        "Changed: tables.max_tables = 200 (recommended: 100)",
        "Changed: tables.max_rows = 99999 (recommended: 10000)",
        "Changed: channels.ops.eu.max_turns_per_message = 500 (recommended: 10)",
        "Changed: sites.max_files = 99999 (recommended: 1000)",
        "Changed: sites.max_bytes = 777 (recommended: 26214400)",
        "Changed: loop_worker.max_response_bytes = 222 (recommended: 1048576)",
        "Changed: sandbox.read",
        "Changed: sandbox.write",
    ] {
        assert!(output.contains(line), "missing {line}: {output}");
    }
    assert!(!output.contains("private-test-path"));
    assert!(!output.contains("another-private-path"));
}

#[cfg(all(feature = "worker-fake", feature = "plane"))]
#[test]
fn doctor_rejects_invalid_plane_limits_without_echoing_values() {
    let root = tempdir().unwrap();
    ok(run_init(root.path(), "\n\n"));
    let path = root.path().join("falcon.toml");
    let base = fs::read_to_string(&path).unwrap();
    for invalid in [
        "max_delegation_depth = 'private-test-value'",
        "max_delegations_per_task = 0",
        "unrecognized_key = 1",
    ] {
        fs::write(&path, format!("{base}\n[plane]\n{invalid}\n")).unwrap();
        let output = falcon(root.path()).arg("doctor").output().unwrap();
        assert!(!output.status.success(), "{invalid}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("Invalid: [plane]"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private-test-value"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-test-value"));
    }
}

#[cfg(all(feature = "worker-fake", feature = "twig", feature = "websearch"))]
fn installer_commands(root: &Path) -> Command {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["brew", "docker"] {
        let path = bin.join(tool);
        fs::write(&path, format!("#!/bin/sh\n/usr/bin/env > {tool}.env\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = falcon(root);
    command.args(["init", "--install-deps"]).env("PATH", &bin);
    command
}

#[cfg(all(feature = "worker-fake", feature = "twig", feature = "websearch"))]
#[test]
fn installers_keep_tool_settings_and_drop_provider_secrets() {
    let root = tempdir().unwrap();
    ok(installer_commands(root.path())
        .env("HOME", root.path())
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .env("DOCKER_CONTEXT", "example")
        .env("FALCON_TELEGRAM_TOKEN", "test-token")
        .env("ANTHROPIC_API_KEY", "test-key")
        .env("CLOUDFLARE_API_TOKEN", "test-cloudflare")
        .stdin(Stdio::null())
        .output()
        .unwrap());
    for (tool, setting) in [
        ("brew", "HOMEBREW_NO_AUTO_UPDATE=1"),
        ("docker", "DOCKER_CONTEXT=example"),
    ] {
        let vars = fs::read_to_string(root.path().join(format!("{tool}.env"))).unwrap();
        assert!(vars.contains("HOME="));
        assert!(vars.contains(setting));
        for secret in [
            "FALCON_TELEGRAM_TOKEN",
            "ANTHROPIC_API_KEY",
            "CLOUDFLARE_API_TOKEN",
        ] {
            assert!(!vars.contains(secret), "{tool} inherited {secret}");
        }
    }
}

#[cfg(all(feature = "worker-fake", feature = "twig", feature = "websearch"))]
#[test]
fn invalid_init_choice_leaves_installers_unstarted() {
    let root = tempdir().unwrap();
    let mut child = installer_commands(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"nope\n").unwrap();
    assert!(!child.wait().unwrap().success());
    for path in ["brew.env", "docker.env", "searxng", "falcon.toml", "agents"] {
        assert!(!root.path().join(path).exists(), "unexpected {path}");
    }
}
