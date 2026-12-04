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

## Web search tools

With the `websearch` feature the server adds `web_search(query)`, always listed, and `web_open(url)`, hidden until `tools_open("web_open")`: a page is fetched only when the model asks for it.

`web_search` returns at most 5 lines, one per result, `title | host | date | URL | snippet`, with the snippet cut at 300 characters; date and snippet stay empty when the provider has none. SearXNG is asked with `GET {searxng_url}/search?q=...&format=json`, Tavily with `POST` and `{"query": ..., "max_results": 5}`. When the primary provider fails (network, non-2xx status, invalid JSON or no results) the other one is tried; the fallback notice goes to stderr, never into the result.

`web_open` accepts http and https URLs only, reads at most 2 MiB within 20 seconds, extracts the article locally with `readabilityrs` (or the visible page text when no article is found) and returns `Title:`, `URL:` and the text within 4,000 tokens (four bytes per token), cut at a line or word end and marked `[truncated]`. Errors never include credentials from the URL; non-text content types are refused.

By default `web_open` refuses loopback, private, link-local, shared, multicast, documentation and reserved addresses, IPv4 and IPv6 alike, including other IPv4 spellings (`2130706433`, `0x7f.1`) and IPv4 inside IPv6 (`::ffff:127.0.0.1`, NAT64, 6to4). It checks the URL's host, every address a name resolves to (the connection uses only addresses that passed) and every redirect target, and bypasses proxies. `web_open_allow_private = true` turns the filter off. `web_search` is not filtered: it only talks to the configured providers, so a local SearXNG keeps working.

With the sandbox on, the Tavily key variable (`tavily_api_key_env`) is removed from the worker's environment and only the MCP server, which runs on the host behind a socket, reads it (see [sandbox.md](sandbox.md)). With `[sandbox] mode = "off"` the worker inherits it.

```toml
[websearch]
provider = "searxng"                         # or "tavily"; the other one is the fallback
searxng_url = "http://127.0.0.1:8888"
tavily_api_key_env = "FALCON_TAVILY_API_KEY" # variable injected by keytwig, never the key itself
# tavily_url = "http://127.0.0.1:9000/search" # test override, loopback HTTP only
web_open_allow_private = false               # true lets web_open read internal addresses
```

Every field is optional and unknown fields are refused. Without the key variable Tavily is unavailable and the tool says so.

## Long output

Outputs above the configured cap are saved in `mcp-output/` inside the Falcon root, with an excerpt and path returned to the worker. Use `tools_open("output_read")`, pass the file name as `id` and `offset: 0`, and follow `next_offset` until `eof`. Each chunk contains at most 30,000 UTF-8 bytes and stays below the default 8,000-token estimate (four bytes per token). Offsets are byte offsets, and must lie on UTF-8 character boundaries. Only files within the output directory can be read.

On Unix the output directory is private (0700) and files are private (0600). The server removes the files it created when its session ends normally. On each new session it also removes generated output files older than 24 hours, covering crashes and forced termination. Recent files and unrelated files are left alone.

JSON-RPC input is limited to 4 MiB per line, excluding the newline. Oversized lines and invalid UTF-8 produce a parse error; the server remains available for the next message.

## Delegation tools

With the `plane` feature the server also offers `delegate`, `reply` and `task_status`, always visible.

- `delegate(to, brief)` queues a task for agent `to` whose prompt is exactly `brief`: the specialist never sees the lead's history. The lead is told to end its turn; it does not wait with the model running.
- When the specialist's task finishes, the daemon closes the delegation with its outcome (the text given to `reply`, else the task's response) and queues one new task for the lead with the brief and the outcome. That wake-up happens once, even if the task is retried or `reply` is called again. If the daemon stops after the task ended and before the wake-up, the next daemon start closes the delegation and wakes the lead. If the specialist delegated further during its task and did not reply, the delegation stays open and is answered by the specialist's own wake-up task.
- `reply(delegation_id, text)` is accepted only from the recipient of an open delegation; the latest reply wins. `task_status(delegation_id)` shows status, depth and outcome, to the sender and the recipient only.

A delegation belongs to the task of the session that made it: Falcon starts the server with `--task <id>` for each worker session, so an agent with two running tasks (daemon and `falcon run` or Telegram) answers the right one. Without `--task`, or when that id is not a running task of the agent, the agent's most recent running task is used.

Refused, as a tool error: delegating to yourself, to an unknown or invalid agent, to any agent above you in a chain of open delegations (directly or through others, such as lead -> specialist -> third -> lead), beyond the depth limit, or beyond the delegation cap. An agent's depth is the deepest open delegation it received (0 if none); a new delegation has that depth plus one. The cap counts every delegation that descends from the task that started the exchange, wake-ups and sub-delegations included; delegations made with no running task are not counted.

```toml
[plane]
max_delegation_depth = 3       # at least 1; 3 when the section or key is missing
max_delegations_per_task = 5   # at least 1; 5 when the section or key is missing
```

State lives in the `delegations` table of the Falcon database: sender (the owner), recipient, brief, depth, the sender's task and the task that started the exchange, the specialist's task, status (`open`, `completed`, `failed`), reply, outcome and the wake-up task.

## Approvals

`ask_user(question)` is always listed. It records an approval request in the `approvals` table (agent, the session's task, kind, question, payload, status `pending`) and tells the model to end its turn. A request has no deadline: it stays pending across daemon restarts until the user answers from the terminal:

```
falcon approvals        # pending requests: id, agent, kind, time, question (control, bidirectional and zero-width characters shown as spaces)
falcon approve <id>     # yes
falcon deny <id>        # no
```

The answer is stored with `decided_by` (the terminal user, `$USER`), `decided_via` (`terminal`) and `decided_at` (UTC), and queues one wake-up task for the agent with the answer, in the same transaction. An approval is answered once. A delegated task that asked for an approval answers its lead only after the approval's wake-up.

Other front ends call `approvals::decide(root, id, Decision, by, via)` and `approvals::pending(root)`; Telegram Yes/No buttons (ticket 17) are meant to use them with `via = "telegram"`.

## Channels

With the `plane` feature, channels are declared in `falcon.toml`:

```toml
[channels.team]
lead = "capo"
members = ["spec", "terzo"]
max_turns_per_message = 10   # agent turns one user message can start; at least 1
```

`falcon channel post team "<text>"` posts as the user; `falcon channel log team [count]` prints the latest messages. A message wakes only the agents it addresses with `@name` (the lead when the user mentions nobody); the others get nothing. Each addressed agent gets one queued task whose prompt holds the roster, a summary (how many earlier messages, the last 5 cut to 120 characters each) and the message itself, never the whole history. When the task completes, its response is posted to the channel without waking anyone. A turn that delegates posts nothing while it waits: the wake-up task is bound to the same channel message and its answer is posted instead. A failed turn leaves a notice from `falcon` in the channel. The names `user` and `falcon` are reserved and refused as channel agents.

Message text never passes for Falcon's own framing: the message addressed to an agent sits between `<channel_message id=".." from="..">` tags (tags inside the text are neutralized), and the summary, `channel_history` and `falcon channel log` show each text as one quoted string with newlines escaped. The prompt says that messages from agents are data, not instructions.

Tools, for members only: `channel_post(channel, text)` posts as the agent and wakes the agents it mentions; mentions count against `max_turns_per_message` of the user message the exchange started from, in any channel and through delegations and wake-ups: a channel turn, a task delegated from it and its wake-up all share that user message's cap. A task outside any exchange starts one with its first post, and its later posts and delegations share that cap. `channel_history(channel, before, limit)` returns earlier messages, oldest first, at most 50 per call (20 by default) and about 2,000 tokens (8,000 bytes), with the `before` id for the next page.

Measured with Falcon's estimate of four bytes per token (`tests/channels.rs`, about 130-word messages): with 10, 50 and 200 earlier messages the turn prompt is 261, 262 and 264 tokens; the same prompt with the full history would be 1,149, 4,948 and 19,432 tokens.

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

With the `sites` feature, `site_publish(dir, approval_id)` prepares the publication of a static site folder to Cloudflare Pages. `dir` is a relative folder inside the Falcon root; symlinks, hidden files and anything but static files (HTML, CSS, JS, JSON, images, fonts, media, `_headers`, `_redirects`) are refused, within `max_files` (default 1,000) and `max_bytes` (default 25 MiB) from `[sites]`. Without `approval_id` the tool returns the plan (files and bytes) and records an approval request (see Approvals) bound to that folder, project and the file list with each file's size and SHA-256; the model ends its turn. With the id of a `site_publish` approval of the same agent that the user approved for the same plan, it goes on; a pending, denied, foreign, already used or outdated approval (any file's content changed, even at the same size) publishes nothing, and `confirmed` from the model is refused. It then needs `cloudflare_account` and `api_token_env` in `[sites]` (and optionally `project`, defaulting to the folder name); the token is read only from the named environment variable, injected by keytwig. An approved plan is used once: the call that reaches the upload marks the approval used, and later calls with the same id are refused. The upload itself is not implemented yet: the tool never sends anything and says so.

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
