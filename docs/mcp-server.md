# Falcon MCP server

Build with `--features mcp` (plus the worker features you use). In `falcon.toml`:

```toml
mcp = true                    # start Falcon's MCP server in every Claude and Codex session
skills_dir = "~/skills"       # shared skills folder; `~` is the home folder, relative paths start at the Falcon root
mcp_output_cap_tokens = 8000  # optional, default 8000, minimum 1000
```

`mcp` defaults to `false`, which keeps the previous behaviour: no MCP server at all. `mcp = true` in a binary built without the `mcp` feature fails the run with an explicit error.

`mcp_output_cap_tokens` must be at least 1000 (4,000 bytes). Below that the `skill_load` excerpt and the `output_read` chunks no longer fit under the cap and saved outputs cannot be read, so a smaller value is rejected when the configuration is loaded: `falcon enqueue`, `run`, `status`, `daemon` and the server itself exit with `mcp_output_cap_tokens must be at least 1000 (got N)`.

## What the session sees

The worker CLI starts the server itself as `falcon __mcp --root <falcon root> --agent <name>`, a hidden subcommand that speaks MCP (JSON-RPC 2.0, one message per line) on stdio. At session open it lists two tools:

| Tool | Description |
| --- | --- |
| `skill_load(name)` | One sentence plus the skill index: one line per top-level folder of `skills_dir` that has a `SKILL.md`, `- <name>: <description>`, the front-matter `description` cut to 80 characters. Returns that `SKILL.md`. Nested skills load as `group/name`; a group's `SKILL.md` lists them, so the index stays one layer deep. |
| `tools_open(name)` | Lists the hidden extra tools with a short summary each. Opening one adds it to `tools/list` and sends `notifications/tools/list_changed`. Absent when nothing is hidden. |

Extra tools: `skill_file(skill, file)`, which reads a linked file in a skill folder, and `output_read(id, offset)`, which reads a saved output by file name and byte offset. Open each through `tools_open` before calling it.

With `~/skills` (14 top-level groups at the time of writing) the `skill_load` description is 1,413 bytes and `tools_open` 72 bytes; Claude's `/context` estimates 534 and 72 tokens. The index sits in the tool description rather than in the server `instructions`: the same index as instructions measured 644 tokens in `/context` against 606 for the two tool descriptions.

Skills are read in place from `skills_dir`; nothing is copied into the Falcon root, `.claude/` or `.codex/`. Names must be relative paths of plain components; after resolving symlinks the path must stay inside `skills_dir`, so `..`, absolute paths and links pointing outside are refused.

## Long output

Outputs above the configured cap are saved in `mcp-output/` inside the Falcon root, with an excerpt and path returned to the worker. Use `tools_open("output_read")`, pass the file name as `id` and `offset: 0`, and follow `next_offset` until `eof`. Each chunk contains at most 30,000 UTF-8 bytes and stays below the default 8,000-token estimate (four bytes per token). Offsets are byte offsets, and must lie on UTF-8 character boundaries. Only files within the output directory can be read.

On Unix the output directory is private (0700) and files are private (0600). The server removes the files it created when its session ends normally. On each new session it also removes generated output files older than 24 hours, covering crashes and forced termination. Recent files and unrelated files are left alone.

JSON-RPC input is limited to 4 MiB per line, excluding the newline. Oversized lines and invalid UTF-8 produce a parse error; the server remains available for the next message.

## Adding a tool

Add an entry to `TOOLS` in `crates/falcon/src/mcp.rs`: name, one-line summary, description, input schema and a call function `fn(&Context, &Value) -> Result<String, String>`. With `extra: true` the tool stays hidden until `tools_open` reveals it; the output cap applies to tools other than the bounded `output_read` reader.

## Workers

- **Claude**: the server is passed as inline `--mcp-config` JSON with `--strict-mcp-config`, so no other MCP server is loaded. `--tools ""` removes built-in tools only; MCP tools stay, and `--allowedTools mcp__falcon` grants permission for Falcon's tools alone. Claude's `--safe-mode` drops servers given with `--mcp-config`, so with the server on Falcon uses `--restricted` instead: user, project and local settings, installed plugins and `CLAUDE.md` are not loaded (checked with `/context`: no memory files, no plugin tools). Without the server Falcon keeps `--safe-mode` and an empty MCP configuration.
- **Codex**: `codex app-server` gets `-c mcp_servers.falcon.command=...` and `-c mcp_servers.falcon.args=[...]` overrides for that process only; `~/.codex/config.toml` is never edited. Other servers in the user's Codex config remain active.
- **agy**: the CLI only configures MCP servers persistently (`agy mcp add` writes the user configuration), so Falcon does not inject the server into agy sessions; `mcp = true` has no effect there.

## Tables and sites tools

With the `tables` feature the server offers three always-visible tools over shared tables in Falcon's SQLite database. Every agent sees the same tables; a table `x` is stored as `shared_x` and listed in `shared_tables` with its creator.

- `table_create(name, columns)`: names are one lowercase identifier (`a-z`, `0-9`, `_`, starting with a letter, at most 48 characters); table names `tables` and `sqlite*` and column names `id`, `rowid`, `oid` and `_rowid_` are reserved. Every row gets an integer `id`.
- `table_read(name, limit, offset, where)`: rows as compact arrays under `columns`, with `total` and `next_offset` when more rows remain. `limit` is 1 to 200 (default 50); `where` is an object of `column: value` equality tests. Without `name` the tool lists the tables and their row counts.
- `table_update(name, row)`: inserts `row` when it has no `id`, otherwise updates the given columns of that row.

The model never writes SQL: identifiers are validated and quoted, values are JSON strings, numbers, booleans or null bound as parameters. A table has at most 32 columns, a value at most 4,096 bytes and a row at most 16,384 bytes. `[tables]` in `falcon.toml` sets `max_tables` (default 100) and `max_rows` per table (default 10,000); unknown keys are refused.

With the `sites` feature, `site_publish(dir, confirmed)` prepares the publication of a static site folder to Cloudflare Pages. `dir` is a relative folder inside the Falcon root; symlinks, hidden files and anything but static files (HTML, CSS, JS, JSON, images, fonts, media, `_headers`, `_redirects`) are refused, within `max_files` (default 1,000) and `max_bytes` (default 25 MiB) from `[sites]`. Without `confirmed = true` the tool returns the plan (files and bytes) and tells the model to get the user's yes with `ask_user` first. With `confirmed = true` it needs `cloudflare_account` and `api_token_env` in `[sites]` (and optionally `project`, defaulting to the folder name); the token is read only from the named environment variable, injected by keytwig. The upload itself is not implemented yet: the tool never sends anything and says so.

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
