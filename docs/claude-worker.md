# Claude Code worker

Build with `--features worker-claude`. In the agent's `agent.toml` set:

```toml
worker = "claude"
model = "claude-opus-5-5"
```

`falcon run` reads the agent's `AGENTS.md` and passes it as the Claude system prompt. It starts the official `claude` on `PATH` using the locally signed-in subscription, with safe mode, empty MCP configuration, no built-in tools and no session persistence. Claude's CLI is not modified and Falcon does not read OAuth credentials. A short agent instruction is needed to keep the initial context small; this is not guaranteed for arbitrary instructions. Without Falcon's MCP server the worker has no tools. With `mcp = true` in `falcon.toml` it gets only Falcon's MCP tools and runs in restricted mode instead of safe mode; see [mcp-server.md](mcp-server.md).

Usage comes from the final `result.usage` event and is stored as a single turn total; full input includes cache reads and writes. The result is rejected if the CLI fails or omits usage. This is not a per-model-call ledger, and future multi-call worker implementations must preserve call-level accounting separately.
