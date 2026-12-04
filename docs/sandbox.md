# Worker sandbox

Falcon runs every command-line worker (Claude, Codex) and everything it starts confined to a work directory. Falcon's own state (`falcon.toml`, the database, agent instructions, skills) stays outside the worker's reach; Falcon's MCP server runs on the host and the worker talks to it through a socket. The design follows ZeroClaw's runtime security layer (zeroclaw-labs/zeroclaw, `crates/zeroclaw-runtime/src/security`: `bubblewrap.rs`, `landlock.rs`, `seatbelt.rs`, `detect.rs`; Apache-2.0 OR MIT). Falcon's code is its own and is distributed under Falcon's license; ZeroClaw's notices are kept with the reference copy.

## Configuration

```toml
[sandbox]
mode = "auto"      # auto (default), bubblewrap, landlock, seatbelt or off
workdir = "work"   # parent of the agents' working directories (absolute, or relative to the root)
read = []          # extra read-only paths (absolute, or relative to the root)
write = []         # extra writable paths
```

`auto` uses the first backend that works: Bubblewrap, then Landlock on Linux; Seatbelt on macOS. When none works the turn fails with the reasons; Falcon never falls back to running unconfined. Only `mode = "off"` runs workers without a sandbox. Unknown keys and modes are refused.

The work directory is created when missing. It must not contain the Falcon root, `falcon.toml`, the database, the agents directory or the home directory, and no `write` path may overlap Falcon's state; such a configuration is refused before the worker starts. The worker writes its files there, not in the root.

## Falcon state and the MCP server

A worker that could write `falcon.toml` could switch the sandbox off for the next turn (`mode = "off"`) or set a command Falcon runs on the host (such as `memtwig_command`); one that could write the database could approve its own requests. So none of them is reachable:

- The Falcon root is not mounted (Bubblewrap) or not readable (Landlock, Seatbelt); only the work directory inside it is.
- Each agent works in its own directory, `<workdir>/<agent>`; other agents' directories are not visible.
- Falcon's MCP server does not run inside the sandbox. For each turn Falcon creates a private folder `<root>/.falcon-mcp/<id>` (mode 0700) holding a Unix socket and a random token, and mounts or allows that folder only in that turn's sandbox. A small broker on the host listens on the socket and, for each connection that first sends the token, runs `falcon __mcp --root .. --agent .. --task .. --workdir ..` with the agent, task and working directory Falcon chose. The CLI inside starts `falcon __mcp-relay <socket>`, which sends the token and then only copies bytes. Another worker reaches neither the folder nor the token, so it cannot act as this agent. The folder is removed when the turn ends.
- Tools that read the worker's files (`site_publish`) resolve paths in the agent's working directory, never in the Falcon root.
- `falcon approve` and every other command that needs the database fail inside the sandbox: the database is not there.
- Tool secrets read by the MCP server (`[websearch] tavily_api_key_env`, default `FALCON_TAVILY_API_KEY`, and `[sites] api_token_env`) are removed from the worker's environment; the server on the host keeps them.

## Backends

- **Bubblewrap** (Linux): new mount, PID, IPC and UTS namespaces and a new session (no terminal input injection). Inside, only the system directories (read-only), the allowed paths, a private `/tmp` and an empty home directory exist; anything else, `/run/user` included, is simply not there. Writes outside the allowed paths land in throwaway memory and never reach the disk. When the kernel has Landlock ABI 6 or later, abstract Unix sockets and signals to processes outside the sandbox are also refused. Needs `bwrap` and unprivileged user namespaces.
- **Landlock** (Linux, kernel with Landlock ABI 9 or later): the kernel refuses reads, writes and Unix socket connections outside the allowed paths, connections to abstract Unix sockets outside the sandbox, and signals to processes outside it. ABI 9 is required because older versions cannot refuse connections to path Unix sockets such as keytwig's; on older kernels the backend is refused. Landlock cannot give a worker a private copy of a directory, so Codex, which needs one of `~/.codex` (see below), is refused with a message that points to Bubblewrap. The worker gets a private temporary directory in `<workdir>/.falcon-tmp/<pid>`, removed when it exits.
- **Seatbelt** (macOS, Codex refused for the same reason as Landlock): a `sandbox-exec` profile with the same lists. Every path in it is resolved first (`/var` and `/tmp` are links into `/private`, and Seatbelt compares real paths). After `(deny default)` every rule only allows, with exceptions written into the rule (`require-not`), so the profile does not depend on how Seatbelt orders overlapping rules. File contents are readable outside the Falcon root, the home directory and the protected paths, plus the allowed paths; inside the root the worker also sees the names (not the contents) in the folders above its work directory, which `getcwd` needs. Writes are limited to the allowed paths and the user cache directory, read-only entries inside writable directories excluded; signals and process information are limited to the sandbox; Unix socket connections are limited to the writable paths and the system resolver.

## What a worker can reach

| Path | Access | Why |
|---|---|---|
| the agent's work directory (`<workdir>/<agent>`, default `<root>/work/<agent>`) | read, write | the work happens here |
| this turn's MCP folder (`<root>/.falcon-mcp/<id>`) | read, write | the socket and token of the tool broker |
| Falcon root, `falcon.toml`, database, `agents_dir`, `skills_dir`, other agents' directories | none | Falcon's state; reached only through the MCP server on the host |
| `/usr`, `/bin`, `/lib*`, `/etc`, `/opt`, `/nix`, `/sys`, the resolver directory | read | system programs, libraries, certificates, name resolution |
| `/proc`, `/dev` | read (Bubblewrap: private `/proc`) | runtimes need them |
| private temp directory | read, write | `TMPDIR` |
| the `falcon` executable and the worker CLI | read | the relay and the supervisor run from it |
| `~/.local/bin`, `~/.local/share/mise`, `~/.local/lib`, `~/.nvm`, `~/.volta`, `~/.bun`, `~/.npm-global` (when present) | read | where the CLIs are installed |
| Claude, Bubblewrap: entries of `~/.claude` except session state, and `~/.claude.json` | read | configuration, `settings.json`, hooks, `CLAUDE.md`, agents, commands, skills; a symlinked entry shows its target's content |
| Claude, Bubblewrap: `~/.claude/.credentials.json`, `.credentials.lock` | read, write | sign-in; refreshed tokens are written back |
| Claude, Bubblewrap: anything else in `~/.claude` (`projects`, `sessions`, `session-env`, `shell-snapshots`, `todos`, `file-history`, `history.jsonl`, new files) | private, lost after the turn | session state starts empty and never reaches the host |
| Claude, Landlock and Seatbelt: `~/.claude`, `~/.claude.json`, targets of symlinks in `~/.claude` | read | as above |
| Claude, Landlock and Seatbelt: in `~/.claude`: `.credentials.json`, `.credentials.lock`, `statsig`, `telemetry`, `debug`, `cache`, `sessions`, `stats-cache.json`, `.last-cleanup`, and this project's folder in `projects` | read, write | sign-in and state no later session loads as instructions or sources |
| Codex (Bubblewrap only): in `~/.codex`: `config*`, `hooks*`, `AGENTS*`, `requirements*`, `managed_config*`, `rules`, `skills`, `plugins`, `packages`, `prompts`, `agents`, `.hook-trust` (when present) | read | configuration, hooks and instructions; a symlinked entry shows its target's content |
| Codex: `~/.codex/auth.json`, `auth.json.lock`, `auth.lock`, `installation_id` | read, write | sign-in and installation id |
| Codex: anything else in `~/.codex` (sessions, logs, state databases, memories, new files such as `AGENTS.override.md`) | private, lost after the turn | Codex's state starts empty and never reaches the host |
| `[sandbox] read` / `write` | as configured | user choice, checked against the lists here |
| network | open | the CLIs talk to their providers; `web_open` keeps its own address filter |

Never reachable, and refused if `[sandbox]` would expose them: `~/.ssh`, `~/.gnupg`, `~/.config/keytwig`, `~/.local/share/keytwig`, `$XDG_RUNTIME_DIR/keytwig` (the keytwig socket), `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.docker`, `~/.netrc`, `~/.config/gh`, `~/.git-credentials`, and the rest of the home directory.

## Known limits

- **agy** reads its sign-in from the desktop keyring over the D-Bus session bus. Exposing that bus would expose every secret in the keyring and the user's service manager, so Falcon refuses agy inside the sandbox with a clear error; agy runs only with `mode = "off"`. A filtered D-Bus proxy is a possible later step.
- **Codex under Landlock and Seatbelt** is refused (see Backends): they cannot give Codex a private copy of `~/.codex` while keeping its instructions read-only, and without that a worker could leave instructions (`AGENTS.override.md`, prompts, skills) that later Codex sessions read outside the sandbox. Use Bubblewrap; on macOS run Codex with `mode = "off"` for now.
- **Codex under Bubblewrap** keeps no history between Falcon turns in `~/.codex` (sessions, memories): each turn is ephemeral anyway.
- **Claude under Bubblewrap** does not keep its session files on the host; under Landlock and Seatbelt it keeps only the files listed above, so it cannot resume sessions of other projects or leave shell snapshots.
- A symlink in `~/.claude` or `~/.codex` that points to a protected path, Falcon's state or a folder that contains the home directory is not shown.
- Claude cannot write `~/.claude.json` inside the sandbox; Claude keeps working, but settings it would save there (such as onboarding flags) are not kept.
- Inside Bubblewrap the Falcon root exists only as an empty directory around the work directory; writes there are lost.
- Other environment variables are inherited; only tool secrets and the per-worker removals (`ANTHROPIC_*`, `OPENAI_*`, the loop key) are taken out. Keep other secrets out of Falcon's environment or inject them through keytwig.
- The network is not isolated: services listening on localhost TCP stay reachable.
- Codex logs `Permission denied` for entries of `~/.codex/skills` that are symlinks to directories outside the allowed paths; the turn still completes. Add the targets to `[sandbox] read` if Codex should see them.
- **Instructions between turns.** The agent's work directory keeps its files from turn to turn. Before each turn Falcon removes the files the CLIs read as instructions or configuration from it (`CLAUDE.md`, `CLAUDE.local.md`, `AGENTS.md`, `AGENTS.override.md`, `GEMINI.md`, `.claude/`, `.codex/`, `.mcp.json`) and, under Landlock and Seatbelt, Claude's automatic memory for the project (`~/.claude/projects/<project>/memory`), with a notice on stderr: one turn misled by a web page cannot instruct the next. Not covered: such files in subfolders of the work directory, which Claude reads only when it works in that subfolder, and ordinary notes the agent reads on purpose. The agent's own instructions come only from `agents/<name>/AGENTS.md`, which the worker cannot reach.
- **Sign-in files are writable.** `~/.claude/.credentials.json` (and Codex's `auth.json`) stay writable because the CLI writes refreshed tokens back. A worker can therefore spoil them or put another account's sign-in there; the user notices because the CLI asks to sign in again or shows the other account. It cannot replace them with a symlink, remove or rename them (`tests/sandbox.rs`, `sign_in_file_cannot_be_replaced`). A CLI that renews its sign-in by writing a new file and renaming it over the old one fails under Landlock and Seatbelt for the same reason.
- **Turn folders after a crash.** A Falcon killed with `kill -9` leaves its turn folder (`<root>/.falcon-mcp/<id>`, socket and token) behind; the next turn removes folders whose Falcon process no longer exists.
- Seatbelt is exercised only by the macOS CI job; its profile text is also checked by unit tests on every system.
