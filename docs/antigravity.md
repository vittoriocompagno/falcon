# Antigravity worker

Build with `--features worker-agy` and install the official `agy` CLI with a working login. Set the agent's `agent.toml` to:

```toml
worker = "agy"
model = "gemini-4-neon-low"
```

`model = "default"` leaves model choice to the CLI. `binary` is an optional path to the executable, for instance in offline tests. Falcon sends the content of `AGENTS.md` and the task to `agy -p` as one autonomous agent task, not as individual model inference calls. It does not read authentication credentials. The command uses `--output-format stream-json` and closed stdin. Its `--print-timeout` is `worker_timeout_seconds` minus a tenth (at least 1 s, at most 30 s less), so agy can stop cleanly before the supervisor kills it. CLI configuration and permissions remain the user's responsibility.

Each completed usage-bearing step produces a ledger row; the cumulative final result is never added again. The ledger `input` is the full-price total including cache. agy's `input_tokens` does not always follow that convention, so Falcon decides once per turn: for models whose name starts with `claude-` (served through agy with the Anthropic convention) `input_tokens` excludes the cache and every step is stored as `input_tokens + cache_read_tokens + cache_write_tokens`; for other models (Gemini, not yet confirmed on a real turn) `input_tokens` is taken as inclusive, unless one step reports more cache than input, which proves the exclusive convention, and then the whole turn is rebuilt the same way. Rebuilt rows have `input_interpreted = 1`. If a step has no `cache_write_tokens`, the numeric column is 0 for compatibility and `cache_write_reported` is 0: the value is unknown, not a measured zero. A true `cache_write_reported` means it was provided. A step with invalid or missing usage is not counted, but it is never dropped silently: the turn ends with an error naming the step, and the valid steps stay in the ledger. Missing final success produces an error instead of invented token counts. If a task fails after reporting usage, the task is marked failed and the completed step rows remain in the ledger. Existing ledgers get `cache_write_reported` with a default of 1 and `input_interpreted` with a default of 0.

Falcon's MCP server is not injected into agy sessions: agy only configures MCP servers persistently. See [mcp-server.md](mcp-server.md).
