#![cfg(all(
    unix,
    feature = "mcp",
    any(feature = "worker-claude", feature = "worker-codex")
))]
//! The worker CLIs receive Falcon's MCP server only when `mcp = true`. Each fake
//! CLI starts the server exactly as configured and lists its tools, so the test
//! proves the launch line works, not only that it is printed.

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tempfile::tempdir;

/// Python helper shared by the fake CLIs: starts the configured MCP server,
/// initializes it and writes the tool names it lists to `tools.txt`.
const PROBE: &str = r#"
import json, subprocess
def probe(command, args):
    p = subprocess.Popen([command] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    def ask(i, method, params):
        p.stdin.write(json.dumps({'jsonrpc':'2.0','id':i,'method':method,'params':params}) + '\n'); p.stdin.flush()
        return json.loads(p.stdout.readline())
    ask(1, 'initialize', {'protocolVersion':'2025-11-25','capabilities':{},'clientInfo':{'name':'fake','version':'0'}})
    tools = ask(2, 'tools/list', {})['result']['tools']
    p.stdin.close(); p.wait()
    open('tools.txt', 'w').write('\n'.join(t['name'] for t in tools))
"#;

fn root_with_agent(worker: &str, mcp: bool, skills: &Path) -> tempfile::TempDir {
    let root = tempdir().unwrap();
    let agent = root.path().join("agents/tester");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        root.path().join("falcon.toml"),
        format!(
            "database = 'falcon.db'\nagents_dir = 'agents'\nmcp = {mcp}\nskills_dir = '{}'\n",
            skills.display()
        ),
    )
    .unwrap();
    fs::write(agent.join("AGENTS.md"), "Reply briefly.").unwrap();
    fs::write(
        agent.join("agent.toml"),
        format!("worker = '{worker}'\nmodel = 'fixture'\n"),
    )
    .unwrap();
    root
}

#[cfg(feature = "worker-claude")]
fn fake_claude(dir: &Path) {
    let fake = dir.join("claude");
    fs::write(
        &fake,
        format!(
            r##"#!/usr/bin/env python3
import json, sys
{PROBE}
args = sys.argv[1:]
open('arguments.txt', 'w').write('\n'.join(args) + '\n')
config = json.loads(args[args.index('--mcp-config') + 1])
server = config['mcpServers'].get('falcon')
if server:
    probe(server['command'], server['args'])
sys.stdin.read()
print(json.dumps({{'type':'assistant','message':{{'id':'a','usage':{{'input_tokens':1,'cache_read_input_tokens':0,'cache_creation_input_tokens':0}},'content':[{{'type':'text','text':'ok'}}]}}}}))
print(json.dumps({{'type':'result','is_error':False,'result':'ok','usage':{{'input_tokens':1,'cache_read_input_tokens':0,'cache_creation_input_tokens':0,'output_tokens':1}}}}))
"##
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_falcon(root: &Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_falcon"))
        .current_dir(root)
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .args(["run", "--agent", "tester", "hello"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "worker-claude")]
#[test]
fn claude_session_gets_the_falcon_server_when_enabled() {
    let skills = tempdir().unwrap();
    let root = root_with_agent("claude", true, skills.path());
    fake_claude(root.path());

    run_falcon(root.path());

    let args = fs::read_to_string(root.path().join("work/tester/arguments.txt")).unwrap();
    let tools = fs::read_to_string(root.path().join("work/tester/tools.txt")).unwrap();
    assert!(tools.lines().any(|line| line == "skill_load"), "{tools}");
    assert!(tools.lines().any(|line| line == "tools_open"), "{tools}");
    let lines: Vec<&str> = args.lines().collect();
    assert!(lines.contains(&"--strict-mcp-config"), "{args}");
    assert!(lines.contains(&"--restricted"), "{args}");
    assert!(!lines.contains(&"--safe-mode"), "{args}");
    assert!(!lines.contains(&"--bare"), "{args}");
    let allowed = lines.iter().position(|a| *a == "--allowedTools").unwrap();
    assert_eq!(lines[allowed + 1], "mcp__falcon");
    let tools_flag = lines.iter().position(|a| *a == "--tools").unwrap();
    assert_eq!(lines[tools_flag + 1], "");
    // Inside the sandbox the CLI gets a relay; the server itself, with the
    // session's task (`--task 1`), runs on the host behind it.
    assert!(
        args.contains(r#""--task","1""#) || args.contains("__mcp-relay"),
        "{args}"
    );
    assert!(!root.path().join(".claude").exists());
}

#[cfg(feature = "worker-claude")]
#[test]
fn claude_session_without_the_server_keeps_an_empty_mcp_config() {
    let skills = tempdir().unwrap();
    let root = root_with_agent("claude", false, skills.path());
    fake_claude(root.path());

    run_falcon(root.path());

    let args = fs::read_to_string(root.path().join("work/tester/arguments.txt")).unwrap();
    assert!(args.contains("\n{\"mcpServers\":{}}\n"), "{args}");
    assert!(args.contains("--safe-mode\n"), "{args}");
    assert!(!args.contains("--allowedTools"), "{args}");
    assert!(!root.path().join("work/tester/tools.txt").exists());
}

#[cfg(feature = "worker-codex")]
#[test]
fn codex_session_gets_the_falcon_server_through_config_overrides() {
    let skills = tempdir().unwrap();
    let root = root_with_agent("codex", true, skills.path());
    let server = root.path().join("fake-codex");
    fs::write(
        &server,
        format!(
            r##"#!/usr/bin/env python3
import json, sys, tomllib
{PROBE}
args = sys.argv[1:]
open('arguments.txt', 'w').write('\n'.join(args) + '\n')
overrides = {{}}
for i, a in enumerate(args):
    if a == '-c':
        key, value = args[i + 1].split('=', 1)
        overrides[key] = tomllib.loads('v = ' + value)['v']
probe(overrides['mcp_servers.falcon.command'], overrides['mcp_servers.falcon.args'])
def read():
    while True:
        msg = json.loads(sys.stdin.readline())
        if 'id' in msg: return msg
def send(x): print(json.dumps(x), flush=True)
msg = read(); send({{'id':msg['id'],'result':{{}}}})
msg = read(); send({{'id':msg['id'],'result':{{'thread':{{'id':'t1'}},'model':'fixture'}}}})
msg = read(); send({{'id':msg['id'],'result':{{'turn':{{'id':'turn1'}}}}}})
send({{'method':'item/completed','params':{{'threadId':'t1','turnId':'turn1','item':{{'type':'agentMessage','text':'ok','phase':'final_answer'}}}}}})
send({{'method':'thread/tokenUsage/updated','params':{{'threadId':'t1','turnId':'turn1','tokenUsage':{{'total':{{'inputTokens':3,'cachedInputTokens':0,'outputTokens':1}}}}}}}})
send({{'method':'turn/completed','params':{{'threadId':'t1','turn':{{'id':'turn1','status':'completed'}}}}}})
"##
        ),
    )
    .unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.path().join("agents/tester/agent.toml"),
        format!(
            "worker = 'codex'\nmodel = 'fixture'\ncommand = '{}'\n",
            server.display()
        ),
    )
    .unwrap();

    // The Codex worker runs only under Bubblewrap: on macOS `auto` picks
    // Seatbelt, which refuses it, so the test turns the sandbox off there, as
    // a macOS user must.
    if cfg!(target_os = "macos") {
        let config = root.path().join("falcon.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{text}\n[sandbox]\nmode = 'off'\n")).unwrap();
    }

    run_falcon(root.path());

    // In the sandbox's working directory, or the root without the sandbox.
    let tools = fs::read_to_string(root.path().join("work/tester/tools.txt"))
        .or_else(|_| fs::read_to_string(root.path().join("tools.txt")))
        .unwrap();
    assert!(tools.lines().any(|line| line == "skill_load"), "{tools}");
    assert!(tools.lines().any(|line| line == "tools_open"), "{tools}");
    assert!(!root.path().join(".codex").exists());
}
