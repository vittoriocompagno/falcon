# API-key loop worker and idle compaction

Build with `--features worker-loop` (or `--all-features`); the default build does not include it. Configure an OpenAI-compatible chat-completions endpoint and model:

```toml
[loop_worker]
endpoint = "https://example.com/v1/chat/completions"
model = "model-name"
# Optional. Defaults: 900 seconds, strictly more than 32000 tokens.
idle_seconds = 900
idle_tokens = 32000
api_key_env = "FALCON_LOOP_API_KEY"
# Optional. History budget per loop turn (estimated at 4 bytes per token) and
# the largest accepted response body. Defaults: 32000 tokens, 1 MiB.
history_max_tokens = 32000
max_response_bytes = 1048576
```

Configure the agent with `worker = "loop"` and its `model`. The loop worker is text only: one HTTP request per turn, no tools, no internal loop. With global `mcp = true`, explicitly set `mcp = false` on that worker; otherwise the agent is invalid, is listed as `agent <name> invalid: ...` in `falcon status`, and its tasks fail, while the daemon and the other agents keep running. This ticket does not implement ChatGPT sign-in.

Inject the key into Falcon with keytwig; never place it in `falcon.toml` or the database. Example, substituting your own vault secret name:

```sh
keytwig run -k FALCON_LOOP_API_KEY=YOUR_SECRET_NAME -- falcon daemon
```

At startup Falcon moves the variable named by `api_key_env` (or `FALCON_LOOP_API_KEY` without `[loop_worker]`) out of its environment into memory, so command-line workers (`claude`, `codex`, `agy`), their supervisor and the MCP server never inherit it.

Only HTTPS is accepted outside the loopback interface; redirects are disabled. HTTP on loopback is supported for a local fake provider. Responses must contain valid `usage.prompt_tokens` and `usage.completion_tokens` so each successful call can be recorded in the ledger. Usage includes cached input in the input total; a reported cached count is tracked separately. The response body is read with a limit of `max_response_bytes`: a larger answer fails the turn ("loop response exceeds N bytes") and nothing of it is stored.

## History and cache prefix

Past turns are sent only to the `loop` worker; `claude`, `codex`, `agy` and `fake` receive the agent's `AGENTS.md` unchanged, because their CLIs keep their own sessions. A loop request is built as: the instructions as the first system message (identical on every turn, so the provider can cache the prefix), then the latest summary, then the newer completed turns as user/assistant messages, then the new prompt. The first turn of a session carries only instructions and prompt, so its size is that of `AGENTS.md` plus the prompt; keep `AGENTS.md` small to stay under the 5k-token opening target.

The history is capped by `history_max_tokens`: the newest turns are kept and the oldest ones are left out of the prompt once the cap is reached (they stay in SQLite). The estimate is four bytes per token, not a tokenizer count. This keeps an always-busy agent, which never becomes idle, from sending an ever-growing history.

## Idle compaction (opt-in, paid)

Compaction sends the conversation to the paid loop provider, so it is off unless an agent asks for it in its `agent.toml`:

```toml
worker = "loop"
model = "model-name"
idle_compaction = true
```

`idle_compaction = true` is accepted only when the agent's worker chain (primary or failover) contains `loop`; otherwise the agent is invalid and listed in `falcon status`. Agents without the flag, including every `claude`, `codex` or `agy` agent, are never compacted and none of their content reaches the loop provider. When at least one agent has the flag, `falcon daemon` prints `falcon: idle compaction enabled for agent <name>: ...` on stderr at startup and `falcon status` shows `agent <name> idle compaction on: ...`. In an agent whose chain mixes CLI workers with a `loop` failover, the flag also sends the CLI turns to the loop provider for summaries and loop history: enable it only if that is acceptable.

The daemon checks opted-in agents every minute in a background thread, so a slow summary request does not stall the queue. After the last completed turn has been idle for at least `idle_seconds` and its input plus output exceeds `idle_tokens`, the configured model summarizes the agent's conversation (the same capped history a loop turn would see). The summary and the original turns remain in SQLite; the next loop turn receives the summary plus newer turns. Summary calls are recorded as `loop-compaction` tasks and ledger entries. An SQLite lease prevents two live daemons from simultaneously requesting the same summary. `falcon compact` performs the same check once, which is useful for maintenance and tests.

A failed summary (HTTP error, timeout, oversized or invalid response) does not stop the pass: the other agents are still processed, the failure is printed on stderr and `falcon compact` exits non-zero. The failing agent is postponed in the `compaction_backoff` table: 60 seconds after the first failure, doubling on each further failure up to six hours. A success clears its backoff.

The current storage groups conversation history by agent, not by independent session ID. An interrupted API call may have been billed before its usage was received; a crashed process cannot reconstruct that provider-side usage. A lock expires after five minutes, so an interrupted call can be retried. Task idempotency is covered by ticket 28.
