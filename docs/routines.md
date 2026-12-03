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

A routine can have a schedule, a webhook, or both. A schedule uses either `daily_utc` (`HH:MM`, UTC) or positive `every_seconds`. The first daemon tick after a scheduled instant enqueues the task. On startup, a daily routine whose time has already passed runs once for that UTC day; interval routines run once for the current interval. Missed earlier days or intervals are not replayed. A durable unique slot and the task insertion share one SQLite transaction, preventing duplicates when multiple daemons see the same slot. A task failing later follows the existing task retry policy.

For webhooks, provide the named token environment variable to the daemon process. The daemon removes those variables from its environment before starting workers. Send an HTTP/1.1 POST to `/hooks/<name>` with `Authorization: Bearer <token>`; a valid request returns 202, an invalid token 401, and an unknown name 404. Each valid request creates one task; request bodies are not included in the prompt. Upstream systems should avoid retrying an accepted event unless duplicate tasks are intended. Headers are limited to 8 KiB and request bodies to 64 KiB; chunked transfer encoding is not supported. Only a loopback listener is accepted: to receive events from elsewhere use an authenticated TLS reverse proxy, and prevent it from logging the bearer token. Configuration and tokens are loaded on daemon startup, so restart the daemon after changes.
