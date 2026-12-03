use std::{
    error::Error,
    io::{self, Write},
    process::Stdio,
};

use crate::supervisor::Supervised;

use serde::Deserialize;

use crate::core::{Response, Usage as LedgerUsage};

#[derive(Deserialize)]
struct Usage {
    input_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    output_tokens: i64,
}

#[derive(Deserialize)]
struct ResultEvent {
    is_error: bool,
    result: String,
    usage: Usage,
}

pub(crate) fn run(
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
    mcp: Option<&crate::core::McpServer>,
    sandbox: Option<&crate::sandbox::Policy>,
) -> Result<Response, Box<dyn Error>> {
    // Without Falcon's server, safe mode turns off every user customization. Safe
    // mode also drops `--mcp-config` servers, so with the server Falcon uses
    // restricted mode instead: no user/project settings, plugins or CLAUDE.md,
    // and `--strict-mcp-config` keeps any other MCP server out.
    let (mode, mcp_config) = match mcp {
        Some(server) => (
            "--restricted",
            serde_json::json!({"mcpServers":{"falcon":{"type":"stdio","command":server.command,"args":server.args}}})
                .to_string(),
        ),
        None => ("--safe-mode", r#"{"mcpServers":{}}"#.to_owned()),
    };
    let mut command = crate::supervisor::command(std::path::Path::new("claude"), timeout, sandbox)?;
    command.args([
        "-p",
        "--model",
        model,
        "--output-format",
        "stream-json",
        "--verbose",
        mode,
        "--no-session-persistence",
        "--system-prompt",
        instructions,
        "--strict-mcp-config",
        "--mcp-config",
        &mcp_config,
        "--disable-slash-commands",
        "--tools",
        "",
    ]);
    #[cfg(feature = "telegram")]
    if crate::telegram_progress::active() {
        command.arg("--include-partial-messages");
    }
    if mcp.is_some() {
        // `--tools ""` removes built-in tools only; MCP tools need permission in
        // print mode, granted here for Falcon's server alone.
        command.args(["--allowedTools", "mcp__falcon"]);
    }
    command
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("ANTHROPIC_BASE_URL")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    let mut worker = Supervised::spawn(command, timeout)?;
    // Write from a thread: a worker that never reads stdin must not block Falcon
    // past the deadline. A failed write shows up as a missing or failed result.
    let mut stdin = worker.take_stdin().ok_or("Claude stdin unavailable")?;
    let prompt = prompt.to_owned();
    std::thread::spawn(move || {
        let _ = stdin.write_all(prompt.as_bytes());
    });
    let mut result = None;
    let mut limit_reached = false;
    let mut overage = false;
    let read_result: Result<(), Box<dyn Error>> = (|| {
        while let Some(line) = worker.next_line()? {
            if line.trim().is_empty() {
                continue;
            }
            let event: serde_json::Value = serde_json::from_str(&line)?;
            #[cfg(feature = "telegram")]
            if event["type"] == "stream_event"
                && event["event"]["type"] == "content_block_delta"
                && event["event"]["delta"]["type"] == "text_delta"
                && let Some(text) = event["event"]["delta"]["text"].as_str()
            {
                crate::telegram_progress::emit(text);
            }
            limit_reached |= is_limit_event(&event);
            if !overage
                && (event["rate_limit_info"]["isUsingOverage"] == true
                    || event["isUsingOverage"] == true)
            {
                overage = true;
                eprintln!("falcon: warning: Claude reports paid overage usage");
            }
            if event.get("type").and_then(|v| v.as_str()) == Some("result") {
                if result.is_some() {
                    return Err("Claude emitted multiple result events".into());
                }
                result = Some(serde_json::from_value::<ResultEvent>(event)?);
            }
        }
        Ok(())
    })();
    let read_result = match read_result {
        Err(error) if !overage => return Err(error),
        result => result,
    };
    let output = worker.finish();
    let stderr = &output.stderr;
    if result.is_none() && (limit_reached || overage) {
        return Ok(Response {
            text: String::new(),
            model: None,
            usage: Vec::new(),
            error: Some(format!(
                "Claude ended without result ({}){stderr}{}",
                output.describe(),
                read_result
                    .as_ref()
                    .err()
                    .map(|error| format!("; {error}"))
                    .unwrap_or_default()
            )),
            quota_exhausted: limit_reached,
            overage,
        });
    }
    let result = result.ok_or_else(|| {
        io::Error::other(format!(
            "Claude result event missing ({}){stderr}",
            output.describe()
        ))
    })?;
    let error = if let Err(error) = read_result {
        Some(format!("Claude output failed: {error}"))
    } else if result.is_error || !output.success() {
        Some(format!(
            "Claude returned an error result ({}){stderr}",
            output.describe()
        ))
    } else {
        None
    };
    let usage = result.usage;
    if [
        usage.input_tokens,
        usage.cache_read_input_tokens,
        usage.cache_creation_input_tokens,
        usage.output_tokens,
    ]
    .iter()
    .any(|v| *v < 0)
    {
        return Err("Claude returned negative token counts".into());
    }
    let input = usage
        .input_tokens
        .checked_add(usage.cache_read_input_tokens)
        .and_then(|v| v.checked_add(usage.cache_creation_input_tokens))
        .ok_or("Claude input count overflow")?;
    Ok(Response {
        text: result.result,
        model: None,
        quota_exhausted: limit_reached && error.is_some(),
        overage,
        error,
        usage: vec![LedgerUsage {
            input,
            cache_read: usage.cache_read_input_tokens,
            cache_write: usage.cache_creation_input_tokens,
            output: usage.output_tokens,
            cache_write_reported: true,
            input_interpreted: false,
        }],
    })
}

/// Subscription limit signals in Claude Code's stream-json (seen in 2.1.335): a
/// `rate_limit_event` whose status is `rejected`, or a synthetic assistant message
/// tagged `error: "rate_limit"` or `"billing_error"`.
fn is_limit_event(event: &serde_json::Value) -> bool {
    match event.get("type").and_then(|v| v.as_str()) {
        Some("rate_limit_event") => event["rate_limit_info"]["status"] == "rejected",
        Some("assistant") => matches!(
            event.get("error").and_then(|v| v.as_str()),
            Some("rate_limit" | "billing_error")
        ),
        _ => false,
    }
}
