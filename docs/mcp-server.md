# Falcon MCP server

Build with `--features mcp` (plus the worker features you use). In `falcon.toml`:

```toml
mcp = true                    # start Falcon's MCP server in every Claude and Codex session
skills_dir = "~/skills"       # shared skills folder; `~` is the home folder, relative paths start at the Falcon root
mcp_output_cap_tokens = 8000  # optional, default 8000
```

`mcp` defaults to `false`, which keeps the previous behaviour: no MCP server at all. `mcp = true` in a binary built without the `mcp` feature fails the run with an explicit error.

## What the session sees

The worker CLI starts the server itself as `falcon __mcp --root <falcon root> --agent <name>`, a hidden subcommand that speaks MCP (JSON-RPC 2.0, one message per line) on stdio. At session open it lists two tools:

| Tool | Description |
| --- | --- |
| `skill_load(name)` | One sentence plus the skill index: one line per top-level folder of `skills_dir` that has a `SKILL.md`, `- <name>: <description>`, the front-matter `description` cut to 80 characters. Returns that `SKILL.md`. Nested skills load as `group/name`; a group's `SKILL.md` lists them, so the index stays one layer deep. |
| `tools_open(name)` | Lists the hidden extra tools with a short summary each. Opening one adds it to `tools/list` and sends `notifications/tools/list_changed`. Absent when nothing is hidden. |

Extra tool today: `skill_file(skill, file)`, which reads another file of a skill folder (for files a `SKILL.md` links).

With `~/skills` (14 top-level groups at the time of writing) the `skill_load` description is 1,413 bytes and `tools_open` 72 bytes; Claude's `/context` estimates 534 and 72 tokens. The index sits in the tool description rather than in the server `instructions`: the same index as instructions measured 644 tokens in `/context` against 606 for the two tool descriptions.

Skills are read in place from `skills_dir`; nothing is copied into the Falcon root, `.claude/` or `.codex/`. Names must be relative paths of plain components; after resolving symlinks the path must stay inside `skills_dir`, so `..`, absolute paths and links pointing outside are refused.

## Long output

A tool result over the cap is written to `<falcon root>/mcp-output/<agent>-<tool>-<millis>-<pid>-<n>.txt`. The tool returns the first 1,500 bytes, then the size in bytes and estimated tokens and the file path. Tokens are estimated as bytes / 4, rounded up; this is an estimate, not the model tokenizer. The folder is outside `agents/` and never inside `.claude/` or `.codex/`. Falcon does not delete these files.

## Adding a tool

Add an entry to `TOOLS` in `crates/falcon/src/mcp.rs`: name, one-line summary, description, input schema and a call function `fn(&Context, &Value) -> Result<String, String>`. With `extra: true` the tool stays hidden until `tools_open` reveals it; the output cap applies to every tool.

## Workers

- **Claude**: the server is passed as inline `--mcp-config` JSON with `--strict-mcp-config`, so no other MCP server is loaded. `--tools ""` removes built-in tools only; MCP tools stay, and `--allowedTools mcp__falcon` grants permission for Falcon's tools alone. Claude's `--safe-mode` drops servers given with `--mcp-config`, so with the server on Falcon uses `--restricted` instead: user, project and local settings, installed plugins and `CLAUDE.md` are not loaded (checked with `/context`: no memory files, no plugin tools). Without the server Falcon keeps `--safe-mode` and an empty MCP configuration.
- **Codex**: `codex app-server` gets `-c mcp_servers.falcon.command=...` and `-c mcp_servers.falcon.args=[...]` overrides for that process only; `~/.codex/config.toml` is never edited. Other servers in the user's Codex config remain active.
- **agy**: the CLI only configures MCP servers persistently (`agy mcp add` writes the user configuration), so Falcon does not inject the server into agy sessions; `mcp = true` has no effect there.

## Measurement

Real turns on 2026-12-03, prompt `Say hello.`, `AGENTS.md` `Answer in one short sentence.`, `skills_dir = "~/skills"`, ledger values:

| Worker / model | Server | input | cache_read | cache_write | output |
| --- | --- | --- | --- | --- | --- |
| Claude / haiku | off (`--safe-mode`) | 594 | 0 | 592 | 6 |
| Claude / haiku | on (`--restricted`) | 1,783 | 0 | 1,781 | 13 |
| Claude / haiku | off, `--restricted` (direct CLI call) | 594 | 592 | 0 | 6 |

The server adds 1,189 input tokens to a Claude session open (1,783 total, under the 5k target). `/context` attributes 606 of them to the two tool definitions; it does not itemize the remaining ~580 (not verified what they are). Switching from safe mode to restricted mode alone costs nothing.

A Claude turn asking to load a test skill through `skill_load` returned the skill's content (ledger: input 2,527, cache_read 1,199, cache_write 1,324, output 72).

Codex (`gpt-6-astra`): with the server 18,345 input (12,160 cache read, 9 output), without 21,474 (12,160 cache read, 9 output). The session open is dominated by the user's own Codex configuration, and the two single turns do not isolate the server's cost; this needs repeated turns.
