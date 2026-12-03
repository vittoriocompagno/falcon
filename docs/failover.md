# Failover on quota

An agent can declare more than one subscription. The top-level `worker` and `model` in `agent.toml` are the primary worker; each `[[failover]]` entry takes the same fields (`worker`, `model`, and `binary`, `command` or `response_file` where the worker uses them) and is tried in order:

```toml
worker = "agy"
model = "gemini-4-neon-low"

[[failover]]
worker = "claude"
model = "haiku"

[[failover]]
worker = "codex"
model = "gpt-6.2-sol"
```

Files without `[[failover]]` keep working unchanged.

## When Falcon switches

Only an exhausted quota or a rate limit moves the task to the next worker; any other error fails the task as before. Falcon never adds workers on its own and never falls back to paid APIs: only the workers listed by the user are tried. When every worker is out of quota the task fails with `every worker is out of quota`.

Signals read from each official CLI:

| worker | signal |
|---|---|
| claude (Claude Code 2.1.335, stream-json) | `rate_limit_event` with `rate_limit_info.status = "rejected"`, or an `assistant` event with `error` `rate_limit` or `billing_error`, on a turn that ends in error |
| codex (codex-cli 0.173.0 app server) | `turn/completed` failed with `codexErrorInfo` `usageLimitExceeded` or `rateLimitExceeded`, or a variant carrying `httpStatusCode: 429` |
| agy (1.5.23) | stderr `AGY_ERROR: {...}` with `status` `RESOURCE_EXHAUSTED` or `error_code` 429, and no final response |

The Claude signal is read from the CLI's stream format; it has not yet been seen on a real exhausted Claude subscription.

## What is recorded

Every worker run is a row in `turns`, with `worker`, `model` and `quota_exhausted`. Usage the refused worker reported stays in the ledger; a refusal before any work has no ledger row. The switch happens inside one attempt of the queue, so it does not consume `max_attempts`. Existing databases get the new `turns` columns on first use.

`falcon status` shows, per task, the worker of the latest turn and the workers left because of quota:

```
task	agent	status	attempts	worker	failover
1	a	completed	1	claude/haiku	agy/gemini-4-neon-low quota
```

`falcon run` also prints `falcon: <worker>/<model> is out of quota, switching to <worker>/<model>` on stderr.

## MCP and paid overage

When `mcp = true` in `falcon.toml`, Falcon passes the MCP server to every Claude or Codex worker in the chain. A worker that does not support MCP must explicitly opt out in its own entry, or Falcon rejects the configuration before running any worker:

```toml
[[failover]]
worker = "agy"
model = "default"
mcp = false
```

Each turn and its available ledger rows record `mcp_enabled`; `falcon status` displays `mcp on` or `mcp off` when MCP is enabled globally. Historical rows with no recorded value remain unknown.

If Claude reports `isUsingOverage`, Falcon emits a warning on stderr and marks the turn and any reported usage rows as `overage`. `falcon status` also displays the warning. If the CLI reports no usage, Falcon records the flag on the turn without inventing token counts.
