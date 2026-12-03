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
