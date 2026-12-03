# Codex worker

Build with `--features worker-codex`. Configure the agent in `agent.toml`:

```toml
worker = "codex"
model = "your-codex-model"
```

`falcon run` starts the official `codex app-server` on stdio and uses the existing Codex login. The worker selects the official `openai` model provider and removes API key and base URL environment overrides for this process. Other user configuration remains active. `AGENTS.md` is sent as `developerInstructions`; Falcon does not copy it into a Codex configuration directory. The thread is ephemeral, starts in the Falcon working directory (the sandbox work directory when the sandbox is on), uses a read-only sandbox and declines approval requests.

The optional `command` path in `agent.toml` selects a Codex-compatible executable, mainly for offline protocol fixtures. Configuration and its executable are trusted local input. The default is `codex` on PATH.

The worker records the last cumulative `thread/tokenUsage/updated` total for the new thread, not the last individual model request. The input field includes cached input. Cache reads and cache writes are stored separately as reported by Codex; zero cache writes means reported zero, not proof the provider never wrote a cache. The ledger model is the model returned by `thread/start`. If a response or usage is missing, Falcon fails the task instead of inventing a zero value.

This worker handles one new thread and one turn per invocation. Resuming conversations, interactive approvals and durable recovery are not implemented here.

With `mcp = true` in `falcon.toml`, Falcon's MCP server is added for that process with `-c mcp_servers.falcon.*` overrides; see [mcp-server.md](mcp-server.md).
