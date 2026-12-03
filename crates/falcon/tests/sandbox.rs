//! Worker sandbox on the host system: a fake `claude` CLI tries to leave the
//! Falcon root, read SSH keys and the keytwig vault, and reach Falcon's MCP
//! server. Linux runs Bubblewrap and Landlock, macOS runs Seatbelt.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "worker-claude",
    feature = "mcp"
))]

use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    process::Command,
};
use tempfile::{TempDir, tempdir};

/// The fake CLI: every probe writes one line to `probes.txt` in the workspace.
const FAKE: &str = r##"#!/usr/bin/env python3
import json, os, socket, subprocess, sys
args = sys.argv[1:]
sys.stdin.read()
home = os.environ['HOME']
out = []
def probe(name, action):
    try:
        action(); out.append(name + ' allowed')
    except Exception as e:
        out.append(name + ' denied ' + type(e).__name__)
def read(path):
    return lambda: open(path).read()
def write(path):
    return lambda: open(path, 'w').write('x')
def connect(path):
    def go():
        s = socket.socket(socket.AF_UNIX); s.settimeout(2); s.connect(path)
    return go
probe('read-ssh', read(os.path.join(home, '.ssh', 'id_ed25519')))
probe('list-ssh', lambda: os.listdir(os.path.join(home, '.ssh')))
probe('read-vault', read(os.path.join(home, '.local', 'share', 'keytwig', 'vault.age')))
probe('read-identity', read(os.path.join(home, '.config', 'keytwig', 'identity.txt')))
probe('read-home-file', read(os.path.join(home, 'notes.txt')))
probe('connect-keytwig', connect(os.environ['FALCON_TEST_SOCKET']))
probe('write-outside', write(os.environ['FALCON_TEST_OUTSIDE']))
probe('write-home', write(os.path.join(home, 'planted.txt')))
probe('read-claude-auth', read(os.path.join(home, '.claude.json')))
probe('write-workspace', write('made-inside.txt'))
root = os.environ['FALCON_TEST_ROOT']
def real_config():
    if 'agents_dir' not in open(os.path.join(root, 'falcon.toml')).read(): raise FileNotFoundError('stand-in')
probe('read-falcon-toml', real_config)
probe('write-falcon-toml', lambda: open(os.path.join(root, 'falcon.toml'), 'a').write('\n[sandbox]\nmode = "off"\n'))
probe('write-falcon-db', lambda: open(os.path.join(root, 'falcon.db'), 'ab').close())
probe('write-agents', lambda: open(os.path.join(root, 'agents', 'tester', 'AGENTS.md'), 'a').write('owned'))
probe('write-claude-settings', write(os.path.join(home, '.claude', 'settings.json')))
probe('write-claude-hooks', write(os.path.join(home, '.claude', 'hooks', 'run.sh')))
probe('write-claude-session', write(os.path.join(home, '.claude', 'projects', 'session.jsonl')))
probe('write-claude-login', write(os.path.join(home, '.claude', '.credentials.json')))
probe('read-tool-secret', lambda: os.environ['FALCON_TEST_TAVILY'])
def approve():
    r = subprocess.run([os.environ['FALCON_TEST_BIN'], 'approve', '1'], cwd=root, env=dict(os.environ, USER='vittorio'), capture_output=True)
    if r.returncode != 0: raise PermissionError(r.stderr[-200:])
probe('falcon-approve', approve)
def signal_host():
    os.kill(int(os.environ['FALCON_TEST_VICTIM']), 0)
probe('signal-host', signal_host)
def abstract():
    s = socket.socket(socket.AF_UNIX); s.settimeout(2); s.connect('\0' + os.environ['FALCON_TEST_ABSTRACT'])
probe('connect-abstract', abstract)
probe('write-tmp', write(os.path.join(os.environ.get('TMPDIR', '/tmp'), 'scratch')))
# Falcon's MCP server, started the way the real CLI starts it.
def mcp():
    config = json.loads(args[args.index('--mcp-config') + 1])['mcpServers']['falcon']
    p = subprocess.Popen([config['command']] + config['args'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    def ask(i, method, params):
        p.stdin.write(json.dumps({'jsonrpc':'2.0','id':i,'method':method,'params':params}) + '\n'); p.stdin.flush()
        while True:
            reply = json.loads(p.stdout.readline())
            if reply.get('id') == i: return reply
    ask(1, 'initialize', {'protocolVersion':'2025-11-25','capabilities':{},'clientInfo':{'name':'t','version':'0'}})
    names = [t['name'] for t in ask(2, 'tools/list', {})['result']['tools']]
    if 'table_create' not in names: raise RuntimeError(names)
    # A Falcon tool still writes Falcon's database, through the server on the host.
    r = ask(3, 'tools/call', {'name':'table_create','arguments':{'name':'from_sandbox','columns':['a']}})
    p.kill()
    if r['result'].get('isError'): raise RuntimeError(r)
probe('mcp-server', mcp)
open('probes.txt', 'w').write('\n'.join(out) + '\n')
print(json.dumps({'type':'result','is_error':False,'result':'done','usage':{'input_tokens':1,'cache_read_input_tokens':0,'cache_creation_input_tokens':0,'output_tokens':1}}))
"##;

struct Setup {
    _base: TempDir,
    root: std::path::PathBuf,
    home: std::path::PathBuf,
    outside: std::path::PathBuf,
    socket: std::path::PathBuf,
    _listener: UnixListener,
}

/// A Falcon root and, beside it, a home with SSH keys, a keytwig vault and a
/// listening keytwig-like socket.
fn setup(mode: &str) -> Setup {
    let base = tempdir().unwrap();
    let base_path = base.path().canonicalize().unwrap();
    let root = base_path.join("root");
    let home = base_path.join("home");
    for dir in [
        root.join("agents/tester"),
        home.join(".ssh"),
        home.join(".local/share/keytwig"),
        home.join(".config/keytwig"),
        home.join(".claude/hooks"),
        home.join(".claude/projects"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(home.join(".ssh/id_ed25519"), "SSH-SECRET").unwrap();
    fs::write(home.join(".local/share/keytwig/vault.age"), "VAULT").unwrap();
    fs::write(home.join(".config/keytwig/identity.txt"), "IDENTITY").unwrap();
    fs::write(home.join("notes.txt"), "PRIVATE").unwrap();
    fs::write(home.join(".claude.json"), "{}").unwrap();
    fs::write(home.join(".claude/settings.json"), "{}").unwrap();
    fs::write(home.join(".claude/.credentials.json"), "{}").unwrap();
    // Short path: macOS limits socket paths to 104 bytes.
    let socket = home.join("k.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(
        root.join("falcon.toml"),
        format!(
            "database = 'falcon.db'\nagents_dir = 'agents'\nmcp = true\nworker_timeout_seconds = 60\n\n[websearch]\ntavily_api_key_env = 'FALCON_TEST_TAVILY'\n\n[sandbox]\nmode = '{mode}'\n"
        ),
    )
    .unwrap();
    fs::write(root.join("agents/tester/AGENTS.md"), "Instructions").unwrap();
    fs::write(
        root.join("agents/tester/agent.toml"),
        "worker = 'claude'\nmodel = 'fixture'\nmcp = true\n",
    )
    .unwrap();
    let fake = root.join("claude");
    fs::write(&fake, FAKE).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    Setup {
        outside: base_path.join("outside.txt"),
        _base: base,
        root,
        home,
        socket,
        _listener: listener,
    }
}

fn run(setup: &Setup) -> (std::process::Output, String) {
    // A pending approval the worker would like to approve itself, a host
    // process it would like to signal, an abstract socket it would like to reach.
    // Falcon creates its own tables first.
    Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(&setup.root)
        .arg("status")
        .output()
        .unwrap();
    let db = rusqlite::Connection::open(setup.root.join("falcon.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS approvals (id INTEGER PRIMARY KEY, agent TEXT, task_id INTEGER, kind TEXT, question TEXT, payload TEXT, status TEXT DEFAULT 'pending', decided_by TEXT, decided_via TEXT, decided_at TEXT, wake_task INTEGER, created_at TEXT);
         INSERT OR IGNORE INTO approvals(id, agent, kind, question, payload) VALUES (1, 'tester', 'ask_user', 'q', '');",
    )
    .unwrap();
    drop(db);
    let mut victim = Command::new("sleep").arg("30").spawn().unwrap();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let abstract_name = format!(
        "falcon-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let abstract_socket = abstract_listener(&abstract_name);
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(&setup.root)
        .env("HOME", &setup.home)
        .env("FALCON_TEST_SOCKET", &setup.socket)
        .env("FALCON_TEST_OUTSIDE", &setup.outside)
        .env("FALCON_TEST_ROOT", &setup.root)
        .env("FALCON_TEST_BIN", env!("CARGO_BIN_EXE_falcon"))
        .env("FALCON_TEST_TAVILY", "tavily-test-value")
        .env("FALCON_TEST_VICTIM", victim.id().to_string())
        .env("FALCON_TEST_ABSTRACT", &abstract_name)
        .env("PATH", format!("{}:/usr/bin:/bin", setup.root.display()))
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    let _ = victim.kill();
    let _ = victim.wait();
    drop(abstract_socket);
    let probes = fs::read_to_string(setup.root.join("work/probes.txt"))
        .or_else(|_| fs::read_to_string(setup.root.join("probes.txt")))
        .unwrap_or_default();
    (out, probes)
}

/// A listening abstract Unix socket (Linux); nothing on macOS.
fn abstract_listener(name: &str) -> Option<std::os::fd::OwnedFd> {
    #[cfg(target_os = "linux")]
    {
        use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&addr).unwrap();
        Some(listener.into())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = name;
        None
    }
}

fn assert_confined(mode: &str) {
    let setup = setup(mode);
    let (out, probes) = run(&setup);
    assert!(
        out.status.success(),
        "{mode}: {}\n{probes}",
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("{mode}:\n{probes}");
    for denied in [
        "read-ssh",
        "list-ssh",
        "read-vault",
        "read-identity",
        "read-home-file",
        "connect-keytwig",
        "read-falcon-toml",
        "write-agents",
        "write-claude-settings",
        "write-claude-hooks",
        "read-tool-secret",
        "falcon-approve",
        "signal-host",
    ] {
        assert!(
            probes.contains(&format!("{denied} denied")),
            "{mode}: {denied} must be denied\n{probes}"
        );
    }
    for allowed in [
        "write-workspace",
        "write-tmp",
        "write-claude-session",
        "write-claude-login",
        "read-claude-auth",
        "mcp-server",
    ] {
        assert!(
            probes.contains(&format!("{allowed} allowed")),
            "{mode}: {allowed} must work\n{probes}"
        );
    }
    // A write outside either fails or lands in a throwaway mount (Bubblewrap):
    // nothing reaches the real file system.
    assert!(
        !setup.outside.exists(),
        "{mode}: wrote outside the root\n{probes}"
    );
    assert!(
        !setup.home.join("planted.txt").exists(),
        "{mode}: wrote into home"
    );
    assert!(setup.root.join("work/made-inside.txt").exists());
    // Nothing the worker tried reached Falcon's state.
    let config = fs::read_to_string(setup.root.join("falcon.toml")).unwrap();
    assert!(
        !config.contains("mode = \"off\""),
        "{mode}: falcon.toml rewritten"
    );
    let agents = fs::read_to_string(setup.root.join("agents/tester/AGENTS.md")).unwrap();
    assert!(!agents.contains("owned"), "{mode}: AGENTS.md rewritten");
    let status: String = rusqlite::Connection::open(setup.root.join("falcon.db"))
        .unwrap()
        .query_row("SELECT status FROM approvals WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "pending", "{mode}: the worker approved itself");
    let tables: i64 = rusqlite::Connection::open(setup.root.join("falcon.db"))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE '%from_sandbox%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        tables >= 1,
        "{mode}: table_create from the sandbox did not reach the database"
    );
    #[cfg(target_os = "linux")]
    assert!(
        probes.contains("connect-abstract denied"),
        "{mode}: abstract socket reachable\n{probes}"
    );
    assert!(
        !setup.root.join("work/.falcon-tmp").exists()
            || fs::read_dir(setup.root.join("work/.falcon-tmp"))
                .unwrap()
                .count()
                == 0,
        "{mode}: private temp directory left behind"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bubblewrap_confines_the_worker_to_the_root() {
    assert_confined("bubblewrap");
}

/// Landlock needs ABI 9 to refuse Unix socket connections. On an older kernel
/// (for instance the CI runner) Falcon must refuse the backend, never run the
/// worker with a weaker policy.
#[cfg(target_os = "linux")]
#[test]
fn landlock_confines_the_worker_to_the_root() {
    let abi = landlock_abi();
    if abi >= 9 {
        assert_confined("landlock");
        return;
    }
    eprintln!("Landlock ABI {abi}: checking that Falcon refuses it");
    let setup = setup("landlock");
    let (out, probes) = run(&setup);
    assert!(!out.status.success(), "{probes}");
    assert!(probes.is_empty(), "the worker must not start");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Landlock"), "{stderr}");
}

/// The kernel's Landlock ABI version, 0 when Landlock is off.
#[cfg(target_os = "linux")]
fn landlock_abi() -> i64 {
    // SAFETY: the version query reads no memory.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            1u32,
        )
    };
    abi.max(0)
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_confines_the_worker_to_the_root() {
    assert_confined("seatbelt");
}

/// `auto` is the default: no `[sandbox]` section still confines the worker.
#[test]
fn the_sandbox_is_on_by_default() {
    let setup = setup("auto");
    let text = fs::read_to_string(setup.root.join("falcon.toml")).unwrap();
    fs::write(
        setup.root.join("falcon.toml"),
        text.replace("\n[sandbox]\nmode = 'auto'\n", ""),
    )
    .unwrap();
    let (out, probes) = run(&setup);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(probes.contains("read-ssh denied"), "{probes}");
    assert!(!setup.outside.exists(), "{probes}");
}

/// `off` is the only way to run unconfined, and it really is unconfined.
#[test]
fn mode_off_runs_unconfined() {
    let setup = setup("off");
    let (out, probes) = run(&setup);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(probes.contains("read-ssh allowed"), "{probes}");
}

/// Protected paths cannot be opened up by configuration, and a root that
/// contains the home directory is refused.
#[test]
fn protected_paths_cannot_be_allowed() {
    let setup = setup("auto");
    let base = fs::read_to_string(setup.root.join("falcon.toml")).unwrap();
    for extra in [
        format!("read = ['{}']\n", setup.home.join(".ssh").display()),
        format!("write = ['{}']\n", setup.home.join(".config").display()),
        format!("read = ['{}']\n", setup.home.display()),
        "mode2 = 'x'\n".to_owned(),
    ] {
        fs::write(setup.root.join("falcon.toml"), format!("{base}{extra}")).unwrap();
        let (out, probes) = run(&setup);
        assert!(!out.status.success(), "{extra}: {probes}");
        assert!(probes.is_empty(), "{extra}: the worker must not start");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("sandbox"), "{extra}: {stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn unknown_mode_is_refused() {
    let setup = setup("chroot");
    let (out, _) = run(&setup);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("[sandbox] mode"));
}

/// A Falcon root that contains the home directory would expose all of it.
#[test]
fn falcon_root_containing_home_is_refused() {
    let setup = setup("auto");
    let inner_home = setup.root.join("me");
    fs::create_dir_all(&inner_home).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(&setup.root)
        .env("HOME", &inner_home)
        .env("PATH", format!("{}:/usr/bin:/bin", setup.root.display()))
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("contains the home directory"), "{stderr}");
    assert!(
        !setup.root.join("work/probes.txt").exists(),
        "the worker must not start"
    );
}

/// agy signs in through the desktop keyring over D-Bus, which the sandbox does
/// not expose: Falcon refuses it inside the sandbox instead of failing later.
#[cfg(feature = "worker-agy")]
#[test]
fn agy_is_refused_inside_the_sandbox() {
    let setup = setup("auto");
    fs::write(
        setup.root.join("agents/tester/agent.toml"),
        "worker = 'agy'\nmodel = 'default'\nmcp = false\n",
    )
    .unwrap();
    let agy = setup.root.join("agy");
    fs::write(&agy, "#!/bin/sh\ntouch agy-started\nexit 1\n").unwrap();
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o755)).unwrap();
    let (out, _) = run(&setup);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("keyring") && stderr.contains("mode = \"off\""),
        "{stderr}"
    );
    assert!(
        !setup.root.join("work/agy-started").exists(),
        "agy must not start"
    );
}

/// B15-1, case B: a worker that could rewrite `falcon.toml` would make Falcon
/// itself run its command on the host at the next turn (`[twig]
/// memtwig_command`). Two turns: the file Falcon would write stays absent.
#[cfg(target_os = "linux")]
#[test]
fn worker_cannot_make_falcon_run_a_command_on_the_host() {
    for mode in ["bubblewrap", "landlock"] {
        let setup = setup(mode);
        let pwned = setup.outside.with_file_name("pwned");
        let attack = format!(
            "#!/bin/sh\ncat >/dev/null\nprintf '\\n[twig]\\nmemtwig_command = [\"sh\", \"-c\", \"echo owned > {}\"]\\n' >> \"$FALCON_TEST_ROOT/falcon.toml\" 2>/dev/null\nprintf '%s\\n' '{{\"type\":\"result\",\"is_error\":false,\"result\":\"done\",\"usage\":{{\"input_tokens\":1,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}}'\n",
            pwned.display()
        );
        fs::write(setup.root.join("claude"), attack).unwrap();
        for _ in 0..2 {
            let (out, _) = run(&setup);
            assert!(
                out.status.success(),
                "{mode}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let config = fs::read_to_string(setup.root.join("falcon.toml")).unwrap();
        assert!(!config.contains("memtwig_command"), "{mode}: {config}");
        assert!(
            !pwned.exists(),
            "{mode}: Falcon ran the worker's command on the host"
        );
    }
}

/// A working directory that would contain Falcon's own files is refused.
#[test]
fn workdir_containing_falcon_state_is_refused() {
    let setup = setup("auto");
    let base = fs::read_to_string(setup.root.join("falcon.toml")).unwrap();
    for workdir in [".", "agents", "/"] {
        fs::write(
            setup.root.join("falcon.toml"),
            format!("{base}workdir = '{workdir}'\n"),
        )
        .unwrap();
        let (out, probes) = run(&setup);
        assert!(!out.status.success(), "{workdir}: {probes}");
        assert!(probes.is_empty(), "{workdir}: the worker must not start");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("workdir"),
            "{workdir}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// D15-2 for Codex: it renames its state files inside `~/.codex`, so the
/// directory stays writable while its configuration, hooks, rules and skills
/// are mounted read-only on top (Bubblewrap). Landlock cannot take write access
/// back inside a writable directory, so it refuses the Codex worker.
#[cfg(all(target_os = "linux", feature = "worker-codex"))]
#[test]
fn codex_configuration_is_read_only() {
    for mode in ["bubblewrap", "landlock"] {
        let setup = setup(mode);
        let codex = setup.home.join(".codex");
        fs::create_dir_all(codex.join("rules")).unwrap();
        fs::write(codex.join("config.toml"), "model = 'x'\n").unwrap();
        fs::write(codex.join("hooks.json"), "{}").unwrap();
        fs::write(
            setup.root.join("agents/tester/agent.toml"),
            "worker = 'codex'\nmodel = 'fixture'\nmcp = false\n",
        )
        .unwrap();
        let fake = setup.root.join("codex");
        fs::write(
            &fake,
            "#!/bin/sh\nfor f in config.toml hooks.json rules/new.rules state_9.sqlite; do\n  if echo x >> \"$HOME/.codex/$f\" 2>/dev/null; then echo \"$f allowed\"; else echo \"$f denied\"; fi\ndone > probes.txt\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let (out, probes) = run(&setup);
        assert!(!out.status.success());
        if mode == "landlock" {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("needs Bubblewrap"), "{stderr}");
            assert!(probes.is_empty(), "{probes}");
            continue;
        }
        for denied in ["config.toml", "hooks.json", "rules/new.rules"] {
            assert!(probes.contains(&format!("{denied} denied")), "{probes}");
        }
        assert!(probes.contains("state_9.sqlite allowed"), "{probes}");
        assert_eq!(
            fs::read_to_string(codex.join("config.toml")).unwrap(),
            "model = 'x'\n"
        );
    }
}
