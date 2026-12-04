# Routines

A daemon reads `[[routines]]` in `falcon.toml` at startup. Each routine queues the same normal task as `falcon enqueue`, so the daemon's existing leases, worker rules and ledger apply.

```toml
webhook_listen = "127.0.0.1:8082"

[[routines]]
name = "morning"
agent = "assistant"
prompt = "Check the project status"
daily_utc = "07:30"

[[routines]]
name = "heartbeat"
agent = "assistant"
prompt = "Check pending work"
every_seconds = 3600

[[routines]]
name = "incoming"
agent = "assistant"
prompt = "Process the event"
webhook_token_env = "FALCON_INCOMING_TOKEN"
```

A routine can have a schedule, a webhook, or both. A schedule uses either `daily_utc` (`HH:MM`, UTC) or positive `every_seconds`. The first daemon tick after a scheduled instant enqueues the task. Interval slots are aligned to the Unix epoch, not to the daemon start: with `every_seconds = 3600` tasks are queued on the hour (UTC), and on startup an interval routine runs once for the current interval. A daily routine that has never run before does not run on its first start if its time has already passed today; its first run is the next day at that time. Once it has run (or has been skipped this way) at least once, a later restart after today's time runs it once for that UTC day if that run was missed. Missed earlier days or intervals are not replayed. A durable unique slot and the task insertion share one SQLite transaction, preventing duplicates when multiple daemons see the same slot. A task failing later follows the existing task retry policy.

A routine with `report = "tokens"` and a schedule (`every_seconds` or `daily_utc`), without `agent`, `prompt` or a webhook, queues no task and runs no model: at each scheduled time it stores a summary of the tokens per agent in the 24 hours before that time (turns, input, output, cache read and write, from the ledger) for `falcon telegram` to send (see [Telegram](telegram.md)):

```toml
[[routines]]
name = "daily-tokens"
report = "tokens"
daily_utc = "07:00"
```

For webhooks, provide the named token environment variable to the daemon process. The daemon removes those variables from its environment before starting workers. Send an HTTP/1.1 POST to `/hooks/<name>` with `Authorization: Bearer <token>`; a valid request returns 202, an invalid token 401, and an unknown name 404. Each valid request creates one task; request bodies are not included in the prompt. Upstream systems should avoid retrying an accepted event unless duplicate tasks are intended. Headers are limited to 8 KiB and request bodies to 64 KiB; chunked transfer encoding is not supported. Only a loopback listener is accepted: to receive events from elsewhere use an authenticated TLS reverse proxy, and prevent it from logging the bearer token. Configuration and tokens are loaded on daemon startup, so restart the daemon after changes. Tokens must be at least 32 characters, or the daemon refuses to start; generate one with e.g. `openssl rand -hex 32`. Each routine's agent is checked at startup the same way as `falcon enqueue` (valid `agent.toml`, readable `AGENTS.md`); a routine on a missing or invalid agent stops the daemon with an error naming the routine.

Each webhook connection is served on its own thread with a total deadline of about 2 seconds, so slow or idle clients do not hold up other requests. At most 64 connections are served at once; further connections get 503 until one finishes.

Only one process can listen on `webhook_listen`. A second daemon on the same configuration does not stop when the port is taken: it prints `falcon: webhook not listening: <address> already in use; continuing without webhooks` on stderr, keeps working the queue and the schedules, and `falcon status` shows `daemon <pid>: webhook not listening: <address> already in use` while it runs (the line disappears a few seconds after that daemon stops).
