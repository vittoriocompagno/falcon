# Worker sandbox

Falcon runs every command-line worker (Claude, Codex) and everything it starts confined to a work directory. Falcon's own state (`falcon.toml`, the database, agent instructions, skills) stays outside the worker's reach; Falcon's MCP server runs on the host and the worker talks to it through a socket. The design follows ZeroClaw's runtime security layer (zeroclaw-labs/zeroclaw, `crates/zeroclaw-runtime/src/security`: `bubblewrap.rs`, `landlock.rs`, `seatbelt.rs`, `detect.rs`; Apache-2.0 OR MIT). Falcon's code is its own and is distributed under Falcon's license; ZeroClaw's notices are kept with the reference copy.

## Configuration

```toml
[sandbox]
mode = "auto"      # auto (default), bubblewrap, landlock, seatbelt or off
workdir = "work"   # the worker's working directory (absolute, or relative to the root)
read = []          # extra read-only paths (absolute, or relative to the root)
write = []         # extra writable paths
```

`auto` uses the first backend that works: Bubblewrap, then Landlock on Linux; Seatbelt on macOS. When none works the turn fails with the reasons; Falcon never falls back to running unconfined. Only `mode = "off"` runs workers without a sandbox. Unknown keys and modes are refused.

The work directory is created when missing. It must not contain the Falcon root, `falcon.toml`, the database, the agents directory or the home directory, and no `write` path may overlap Falcon's state; such a configuration is refused before the worker starts. The worker writes its files there, not in the root.

## Falcon state and the MCP server

A worker that could write `falcon.toml` could switch the sandbox off for the next turn (`mode = "off"`) or set a command Falcon runs on the host (such as `memtwig_command`); one that could write the database could approve its own requests. So none of them is reachable:

- The Falcon root is not mounted (Bubblewrap) or not readable (Landlock, Seatbelt); only the work directory inside it is.
- Falcon's MCP server does not run inside the sandbox. Falcon starts a small broker on the host that listens on a Unix socket in `<workdir>/.falcon-mcp/` and runs `falcon __mcp --root .. --agent .. --task ..` for each connection, with the agent and task Falcon chose. The CLI inside starts `falcon __mcp-relay <socket>`, which only copies bytes. Tools still check the agent and task on the host side.
- `falcon approve` and every other command that needs the database fail inside the sandbox: the database is not there.
- Tool secrets read by the MCP server (`[websearch] tavily_api_key_env`, default `FALCON_TAVILY_API_KEY`, and `[sites] api_token_env`) are removed from the worker's environment; the server on the host keeps them.

## Backends

- **Bubblewrap** (Linux): new mount, PID, IPC and UTS namespaces and a new session (no terminal input injection). Inside, only the system directories (read-only), the allowed paths, a private `/tmp` and an empty home directory exist; anything else, `/run/user` included, is simply not there. Writes outside the allowed paths land in throwaway memory and never reach the disk. When the kernel has Landlock ABI 6 or later, abstract Unix sockets and signals to processes outside the sandbox are also refused. Needs `bwrap` and unprivileged user namespaces.
- **Landlock** (Linux, kernel with Landlock ABI 9 or later): the kernel refuses reads, writes and Unix socket connections outside the allowed paths, connections to abstract Unix sockets outside the sandbox, and signals to processes outside it. ABI 9 is required because older versions cannot refuse connections to path Unix sockets such as keytwig's; on older kernels the backend is refused. Landlock cannot make a path read-only inside a writable directory, so a worker that needs that (Codex, see below) is refused with a message that points to Bubblewrap. The worker gets a private temporary directory in `<workdir>/.falcon-tmp/<pid>`, removed when it exits.
- **Seatbelt** (macOS): a `sandbox-exec` profile with the same lists. File contents under the home directory and the Falcon root are unreadable except the allowed paths, writes are limited to the allowed paths and the user cache directory, read-only entries inside writable directories are denied for writing, signals are limited to the sandbox, and Unix socket connections are limited to the writable paths and the system resolver.

## What a worker can reach

| Path | Access | Why |
|---|---|---|
| work directory (`[sandbox] workdir`, default `<root>/work`) | read, write | the work happens here; the MCP socket lives in `.falcon-mcp/` |
| Falcon root, `falcon.toml`, database, `agents_dir`, `skills_dir` | none | Falcon's state; reached only through the MCP server on the host |
| `/usr`, `/bin`, `/lib*`, `/etc`, `/opt`, `/nix`, `/sys`, the resolver directory | read | system programs, libraries, certificates, name resolution |
| `/proc`, `/dev` | read (Bubblewrap: private `/proc`) | runtimes need them |
| private temp directory | read, write | `TMPDIR` |
| the `falcon` executable and the worker CLI | read | the relay and the supervisor run from it |
| `~/.local/bin`, `~/.local/share/mise`, `~/.local/lib`, `~/.nvm`, `~/.volta`, `~/.bun`, `~/.npm-global` (when present) | read | where the CLIs are installed |
| Claude: `~/.claude`, `~/.claude.json` | read | configuration, `settings.json`, hooks, agents, commands, skills |
| Claude: in `~/.claude`: `.credentials.json`, `.credentials.lock`, `projects`, `sessions`, `session-env`, `shell-snapshots`, `todos`, `statsig`, `file-history`, `history.jsonl`, `debug`, `tasks`, `telemetry`, `cache`, `plans`, `paste-cache`, `ide`, `mcp-needs-auth-cache.json`, `stats-cache.json`, `.last-cleanup` | read, write | sign-in (refreshed tokens are written back) and session state |
| Codex: `~/.codex` | read, write | Codex replaces its state files (sign-in, sessions, logs, state databases, `installation_id`) by renaming inside the directory |
| Codex: in `~/.codex`: `config*`, `hooks*`, `AGENTS*`, `requirements*`, `managed_config*`, `rules`, `skills`, `plugins`, `packages`, `prompts`, `agents`, `.hook-trust` | read (Bubblewrap, Seatbelt) | configuration, hooks and instructions; mounted read-only on top of the writable directory |
| `[sandbox] read` / `write` | as configured | user choice, checked against the lists here |
| network | open | the CLIs talk to their providers; `web_open` keeps its own address filter |

Never reachable, and refused if `[sandbox]` would expose them: `~/.ssh`, `~/.gnupg`, `~/.config/keytwig`, `~/.local/share/keytwig`, `$XDG_RUNTIME_DIR/keytwig` (the keytwig socket), `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.docker`, `~/.netrc`, `~/.config/gh`, `~/.git-credentials`, and the rest of the home directory.

## Known limits

- **agy** reads its sign-in from the desktop keyring over the D-Bus session bus. Exposing that bus would expose every secret in the keyring and the user's service manager, so Falcon refuses agy inside the sandbox with a clear error; agy runs only with `mode = "off"`. A filtered D-Bus proxy is a possible later step.
- **Codex under Landlock** is refused (see Backends); use Bubblewrap.
- **Codex under Bubblewrap**: a configuration entry that is a symbolic link (for example `~/.codex/AGENTS.md` linked elsewhere) cannot be mounted over and stays replaceable, and new files can be created at the top of `~/.codex` (for example `AGENTS.override.md`). Keep Codex's instructions as regular files, or watch for such files.
- Claude cannot write `~/.claude.json` inside the sandbox; Claude keeps working, but settings it would save there (such as onboarding flags) are not kept.
- Inside Bubblewrap the Falcon root exists only as an empty directory around the work directory; writes there are lost.
- Other environment variables are inherited; only tool secrets and the per-worker removals (`ANTHROPIC_*`, `OPENAI_*`, the loop key) are taken out. Keep other secrets out of Falcon's environment or inject them through keytwig.
- The network is not isolated: services listening on localhost TCP stay reachable.
- Codex logs `Permission denied` for entries of `~/.codex/skills` that are symlinks to directories outside the allowed paths; the turn still completes. Add the targets to `[sandbox] read` if Codex should see them.
- Seatbelt is exercised only by the macOS CI job.
