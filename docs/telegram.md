# Telegram chat

The optional `telegram` feature uses teloxide long polling. Configure a dedicated bot and its authorized user IDs and routes in `falcon.toml`:

```toml
[telegram]
allowed_users = [123456]
# Turns of different topics that may run at the same time (default 4).
max_parallel_turns = 4
# Where approvals, alerts and reports go (default: the first topic's chat and thread).
notify = { chat_id = 123456 }
# Alert when an agent's tokens today exceed this many times its daily average
# of the last 7 days (default 3), and at least this many tokens (default 100000).
spend_alert_factor = 3
spend_alert_min_tokens = 100000

# A forum topic in a group, or a topic in a private chat.
[[telegram.topics]]
chat_id = -1001234567890
thread_id = 1
agent = "coder"

# A whole private chat without topics: leave out thread_id.
[[telegram.topics]]
chat_id = 123456
agent = "helper"
```

IDs above are examples. Each route is unique and an agent has one configured route. Only messages whose sender ID is in `allowed_users` and whose chat and topic both match a route reach a worker. A route without `thread_id` matches only messages outside any topic.

Every topic agent is checked at startup with the same rules as `falcon enqueue` (valid name, `agent.toml`, `AGENTS.md`, `mcp` settings). A broken agent stops `falcon telegram` with an error before it polls; it never answers in chat with that error.

Obtain the bot token from keytwig, not from configuration or source files:

```sh
keytwig run -k FALCON_TELEGRAM_TOKEN=FALCON_TELEGRAM_BOT_TOKEN -- falcon telegram
```

Use the dedicated bot's keytwig entry. Falcon removes the token from its environment before starting threads and workers. One `falcon telegram` runs per database; a second one exits with an error.

## Delivery

- Each routed message is saved in `telegram_inbox` in the same transaction that advances the polling offset, so a message is neither lost nor run twice. The answer is saved before it is sent: a failed send never reruns the worker.
- Answers longer than 4,096 characters, Telegram's limit for one message, are sent as several messages, split after a newline or a space where possible.
- An empty answer is reported in chat as "the agent returned an empty answer".
- When Telegram refuses an answer for good (HTTP 400, 403 and similar), Falcon writes the reason to stderr and drops that answer. Other topics keep working.
- Network errors, 5xx and 429 are retried with a growing wait (from 250 ms up to one minute, or Telegram's `retry_after`). After 20 failed attempts the answer is dropped and reported on stderr.
- `getUpdates` errors are retried the same way. Only an invalid token (401) stops the bot.
- Turns of different topics run in parallel, up to `max_parallel_turns`. Messages of the same topic run one after the other.
- Worker errors and CLI output go only to Falcon's stderr. The chat gets a short notice that the agent could not answer.
- On SIGTERM or Ctrl-C, running turns are marked `failed` and the process exits. On Linux the supervisor stops their workers at once; elsewhere at the worker timeout. The next start tells the user that the turn was interrupted. Running the turn again is ticket 28.

## Approvals, alerts and reports

`falcon telegram` checks every two seconds (and once in a `--once` run):

- **Approvals.** Each pending approval (`ask_user`, `site_publish`) is sent to the notify chat with **Yes** and **No** buttons. A press decides it through the same path as `falcon approve`/`falcon deny`: the decision is stored once with who (`telegram:<user id> (@username)`), how (`telegram`) and when, and the agent is woken by one task. A press counts only from a user in `allowed_users`, in the notify chat, on the message Falcon sent for that approval, and with button data signed by Falcon: an HMAC-SHA256 keyed by a random secret kept in the database, bound to the chat, the approval and the answer. Anything else is answered "not allowed" or "not valid" and decides nothing. When the approval is already decided (another press, or the terminal), the press shows the outcome and changes nothing. An approval decided at the terminal has its message updated to the outcome and its buttons removed. Control, bidirectional and zero-width characters in the question are shown as spaces.
- **Alerts** go to the notify chat once each: a failed task (not those started from Telegram, whose chat already got the notice), a worker that reported an exhausted quota (Falcon moves to the next failover worker), and an agent whose tokens today (UTC; input, cache write and output) exceed `spend_alert_factor` times its daily average of the last 7 days and `spend_alert_min_tokens`. Spending is only measured, never capped. Tasks and turns from before the first start are not replayed.
- **Reports.** A routine with `report = "tokens"` (see [routines](routines.md)) queues a token summary; `falcon telegram` sends queued reports to the notify chat. A message Telegram refuses for good is dropped and logged; others are retried, up to 20 attempts.

## Live preview

While Claude Code or Codex writes, Falcon shows the partial text at most once per second. Private chats use `sendMessageDraft`; groups and forum topics send one preview message and edit it, then the final answer replaces the preview. Preview failures are logged and do not stop the turn.

## Testing

`falcon telegram --once` polls once without waiting, runs the received turns, delivers their answers and exits; undelivered answers wait for the next run. `--test-api-url http://127.0.0.1:PORT` points the bot at a fake Telegram server for integration tests; only loopback HTTP is accepted, and only through this flag. Do not use a real bot's token with a test endpoint.
