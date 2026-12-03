# First run with the fake worker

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

`falcon.db` stores tasks, turns and ledger rows. A failed worker leaves a failed task without a fabricated turn or usage. Saving a successful turn and its ledger row is transactional. The fake worker is for offline tests; the other worker features are placeholders.

Run `falcon tokens` in the same directory to report totals per turn, agent and UTC day. Filter with `--agent NAME`, `--from YYYY-MM-DD`, and `--to YYYY-MM-DD`; dates are inclusive. Output is tab-separated. `input` is the full-price total and includes cache; `cache_read` and `cache_write` are separate diagnostics and must not be added to it. When any row in a group has unreported cache writes, the group displays `unknown` instead of a misleading sum.

## Queue and daemon

Use `falcon enqueue --agent example "hello"` to add a task, `falcon daemon` to process it, and `falcon status` to list task IDs, agents, states and attempts. The daemon renews a SQLite lease while the worker runs. The default lease is 45 seconds; `lease_seconds` changes it. After a crash, another daemon can claim the task when the lease expires; `max_attempts` defaults to 3. Completed attempts whose lease expired are recorded as superseded, without changing the current task state. Their usage remains in the ledger.

Recovery is at least once: a worker interrupted after an external side effect may repeat that effect. Expired or lost leases can also permit overlapping execution; workers handling effects must be idempotent. Explicit worker errors are marked failed, not retried automatically. Immediate `falcon run` is separate from the durable queue and is not recovered by the daemon. Deadlines persisted in SQLite use wall-clock time; heartbeat waits and worker timeouts use monotonic elapsed time. `worker_timeout_seconds` defaults to 120 seconds. On Unix, a supervisor stops the worker process group on timeout or parent death. The fake worker runs in process and is not covered by this timeout.
