# Worker sandbox

Falcon runs every command-line worker (Claude, Codex) and everything it starts, Falcon's own MCP server included, confined to the Falcon root. The design follows ZeroClaw's runtime security layer (zeroclaw-labs/zeroclaw, `crates/zeroclaw-runtime/src/security`: `bubblewrap.rs`, `landlock.rs`, `seatbelt.rs`, `detect.rs`; Apache-2.0 OR MIT). Falcon's code is its own and is distributed under Falcon's license; ZeroClaw's notices are kept with the reference copy.

## Configuration

```toml
[sandbox]
mode = "auto"      # auto (default), bubblewrap, landlock, seatbelt or off
read = []          # extra read-only paths (absolute, or relative to the root)
write = []         # extra writable paths
```

`auto` uses the first backend that works: Bubblewrap, then Landlock on Linux; Seatbelt on macOS. When none works the turn fails with the reasons; Falcon never falls back to running unconfined. Only `mode = "off"` runs workers without a sandbox. Unknown keys and modes are refused.

## Backends

- **Bubblewrap** (Linux): new mount, PID, IPC and UTS namespaces. Inside, only the system directories (read-only), the allowed paths, a private `/tmp` and an empty home directory exist; anything else, `/run/user` included, is simply not there. Writes outside the allowed paths land in throwaway memory and never reach the disk. Needs `bwrap` and unprivileged user namespaces.
- **Landlock** (Linux, kernel with Landlock ABI 9 or later): the kernel refuses reads, writes and Unix socket connections outside the allowed paths. ABI 9 is required because older versions cannot refuse connections to Unix sockets such as keytwig's; on older kernels the backend is refused. The worker gets a private temporary directory in `<root>/.falcon-tmp/<pid>`, removed when it exits.
- **Seatbelt** (macOS): a `sandbox-exec` profile with the same lists. File contents under the home directory are unreadable except the allowed paths, writes are limited to the allowed paths and the user cache directory, and Unix socket connections are limited to the writable paths and the system resolver.

## What a worker can reach

| Path | Access | Why |
|---|---|---|
| Falcon root | read, write | the work happens here; Falcon's database for the MCP server |
| `/usr`, `/bin`, `/lib*`, `/etc`, `/opt`, `/nix`, `/sys`, the resolver directory | read | system programs, libraries, certificates, name resolution |
| `/proc`, `/dev` | read (Bubblewrap: private `/proc`) | runtimes need them |
| private temp directory | read, write | `TMPDIR` |
| directory of the `falcon` executable | read | the MCP server and the supervisor run from it |
| `~/.local/bin`, `~/.local/share/mise`, `~/.local/lib`, `~/.nvm`, `~/.volta`, `~/.bun`, `~/.npm-global` (when present) | read | where the CLIs are installed |
| Claude: `~/.claude`, `~/.claude.json` | read, write | its configuration and sign-in; refreshed tokens are written back |
| Codex: `~/.codex` | read, write | its configuration and sign-in |
| `skills_dir`, `agents_dir` of `falcon.toml` | read | skills and agent instructions |
| `[sandbox] read` / `write` | as configured | user choice, checked against the list below |
| network | open | the CLIs talk to their providers; `web_open` keeps its own address filter |

Never reachable, and refused if `[sandbox]` or the root would expose them: `~/.ssh`, `~/.gnupg`, `~/.config/keytwig`, `~/.local/share/keytwig`, `$XDG_RUNTIME_DIR/keytwig` (the keytwig socket), `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.docker`, `~/.netrc`, `~/.config/gh`, `~/.git-credentials`, and the rest of the home directory. A Falcon root that contains the home directory is refused.

## Known limits

- **agy** reads its sign-in from the desktop keyring over the D-Bus session bus. Exposing that bus would expose every secret in the keyring and the user's service manager, so Falcon refuses agy inside the sandbox with a clear error; agy runs only with `mode = "off"`. A filtered D-Bus proxy is a possible later step.
- The worker's environment is inherited. A key injected for a tool (for example the Tavily key for `web_search`) is readable by the worker, because Falcon's MCP server runs inside the worker's sandbox. Keeping such keys out needs a broker outside the sandbox.
- The network is not isolated: services listening on localhost TCP stay reachable.
- Codex logs `Permission denied` for entries of `~/.codex/skills` that are symlinks to directories outside the allowed paths; the turn still completes. Add the targets to `[sandbox] read` if Codex should see them.
- Seatbelt is exercised only by the macOS CI job.
