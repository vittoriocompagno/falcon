# First run

Build Falcon with its default Cargo features for an offline demo, or add
`--all-features` for the worker and service checks below. Run these commands
from a new working directory:

```sh
falcon init
falcon doctor
falcon run --agent assistant "hello"
```

`init` checks available worker CLIs and asks which to use. It offers Claude
Code and Codex if their local login checks pass, and the offline demo when
`worker-fake` is built. Sign in with `claude auth login` or `codex login`
and rerun setup if needed. Antigravity's CLI presence is reported, and its
login must be checked in `agy`. Set it up separately using
[Antigravity](antigravity.md) and [the sandbox guide](sandbox.md).

The starter team has an assistant, a researcher and a coder. All three use
the selected worker and model. The SQLite database is created on the first
turn. Setup refuses to overwrite an existing configuration, agents directory
or database. The fake worker gives a fixed response for an offline test.

## Install local services

With the `twig` and `websearch` features, use `falcon init --install-deps`
to install missing memtwig and keytwig binaries from the official Homebrew
tap and start SearXNG with Docker Compose after setup accepts your answers.
The generated Compose file pins the SearXNG image by digest. Have Homebrew
and a local Docker engine with the Compose plugin available on Linux or macOS. Docker must
have port 8888 free on IPv4 loopback. Setup writes the Compose project to
`searxng/`, with JSON search enabled and access bound to `127.0.0.1:8888`.
To stop it, run `docker compose --file searxng/compose.yaml down`. If you
already have SearXNG on that address, use plain `falcon init` to reuse it.

You can also install [memtwig](https://github.com/memtwig/memtwig#quick-start),
[keytwig](https://github.com/keytwig/keytwig#install) and
[SearXNG](https://docs.searxng.org/admin/installation-docker.html) individually.
Run `memtwig setup` if you need a memory vault and `keytwig init` if you
need a secrets vault. Setup enables twig integration for the installed tools
when selecting a real CLI worker. See [twig configuration](twig.md) and
[search configuration](mcp-server.md#web-search-tools).

## Optional Telegram bot

1. Open **@BotFather** in the official Telegram client and send `/newbot`.
   Follow its prompts and create a dedicated bot for Falcon.
2. Run `keytwig set FALCON_TELEGRAM_BOT_TOKEN` and paste the token at the
   hidden prompt. Keep the token out of configuration, command arguments and
   shell history.
3. Open a private chat with the bot and press **Start**. With the bot stopped,
   use Telegram's [getUpdates](https://core.telegram.org/bots/api#getupdates)
   to find the numeric ID of your private message. For example, with Python 3
   installed, the command below prints the IDs of private `/start` messages.
   Use your own ID. If there are multiple IDs, verify your own before entering it.

   ```sh
   keytwig run -k FALCON_TELEGRAM_TOKEN=FALCON_TELEGRAM_BOT_TOKEN -- python3 - <<'PYTHON'
   import json
   import os
   import urllib.request

   try:
       opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
       url = "https://api.telegram.org/bot" + os.environ["FALCON_TELEGRAM_TOKEN"] + "/getUpdates"
       with opener.open(url, timeout=10) as response:
           updates = json.load(response)["result"]
   except Exception:
       raise SystemExit("Could not read Bot API updates. Check the token and bot polling status.") from None

   for update in updates:
       message = update.get("message", {})
       chat = message.get("chat", {})
       if chat.get("type") == "private" and message.get("text") == "/start":
           print(chat["id"])
   PYTHON
   ```

4. Enter the ID at the optional Telegram prompt in `falcon init`. The ID is
   used for both the allowlist and the private chat routed to `assistant`.
   Start polling from the Falcon directory:

   ```sh
   keytwig run -k FALCON_TELEGRAM_TOKEN=FALCON_TELEGRAM_BOT_TOKEN -- falcon telegram
   ```

For groups and forum topics, see [Telegram configuration](telegram.md).

## Diagnose setup

`falcon doctor` reports missing local prerequisites, configured agents that
cannot run, and numeric settings that differ from Falcon's defaults.
Differences from defaults are advisory. Doctor exits unsuccessfully for
invalid core configuration, missing configured prerequisites or failed
checks of a local SearXNG endpoint. It reads configuration and runs local
status checks without creating a database, resolving vault secrets or polling
Telegram. Provider model access is checked when you run a real turn.

## Manual offline setup

Build with the default Cargo features. In a working directory, create `falcon.toml`:

```toml
database = "falcon.db"
agents_dir = "agents"
```

Create `agents/example/AGENTS.md` with the agent's instructions and `agents/example/agent.toml`:

```toml
worker = "fake"
model = "fixture-model"
response_file = "response.toml"
```

Create `agents/example/response.toml`:

```toml
response = "Hello from Falcon"
input = 120
cache_read = 80
cache_write = 20
output = 12
```

Run `falcon run --agent example "hello"` from the directory containing `falcon.toml`.
Paths in `falcon.toml` are relative to that directory; `response_file` is relative to the agent directory. Absolute paths are also accepted. The fake worker returns the fixture response and counts; it does not call a model. `input` is the full input count, including cache reads and writes, which are kept separately in the ledger. The worker validates that cache counts fit inside the input total.

`falcon.db` stores tasks, turns and ledger rows. A failed worker leaves a failed task without a fabricated turn or usage. Saving a successful turn and its ledger row is transactional. The fake worker is for offline tests.

Run `falcon tokens` in the same directory to report totals per turn, agent and UTC day. Filter with `--agent NAME`, `--from YYYY-MM-DD`, and `--to YYYY-MM-DD`; dates are inclusive. Output is tab-separated. `input` is the full-price total and includes cache; `cache_read` and `cache_write` are separate diagnostics and must not be added to it. When any row in a group has unreported cache writes, the group displays `unknown` instead of a misleading sum.

## Queue and daemon

Use `falcon enqueue --agent example "hello"` to add a task, `falcon daemon` to process it, and `falcon status` to list task IDs, agents, states and attempts. The daemon renews a SQLite lease while the worker runs. The default lease is 45 seconds; `lease_seconds` changes it. After a crash, another daemon can claim the task when the lease expires; `max_attempts` defaults to 3. Completed attempts whose lease expired are recorded as superseded, without changing the current task state. Their usage remains in the ledger.

Recovery is at least once: a worker interrupted after an external side effect may repeat that effect. Expired or lost leases can also permit overlapping execution; workers handling effects must be idempotent. Explicit worker errors are marked failed, not retried automatically. Immediate `falcon run` is separate from the durable queue and is not recovered by the daemon. Deadlines persisted in SQLite use wall-clock time; heartbeat waits and worker timeouts use monotonic elapsed time. `worker_timeout_seconds` defaults to 120 seconds. On Unix, a supervisor stops the worker process group on timeout or parent death. The fake worker runs in process and is not covered by this timeout.
