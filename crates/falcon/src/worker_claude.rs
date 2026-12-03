use std::{
    error::Error,
    io,
    process::{Command, Stdio},
};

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
) -> Result<Response, Box<dyn Error>> {
    let output = Command::new("claude")
        .args([
            "-p",
            prompt,
            "--model",
            model,
            "--output-format",
            "stream-json",
            "--verbose",
            "--safe-mode",
            "--no-session-persistence",
            "--system-prompt",
            instructions,
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--disable-slash-commands",
            "--tools",
            "",
        ])
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("ANTHROPIC_BASE_URL")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!("Claude CLI failed ({})", output.status).into());
    }
    let text = std::str::from_utf8(&output.stdout)?;
    let mut result = None;
    for line in text.lines() {
        let event: serde_json::Value = serde_json::from_str(line)?;
        if event.get("type").and_then(|v| v.as_str()) == Some("result") {
            if result.is_some() {
                return Err("Claude emitted multiple result events".into());
            }
            result = Some(serde_json::from_value::<ResultEvent>(event)?);
        }
    }
    let result = result.ok_or_else(|| io::Error::other("Claude result event missing"))?;
    if result.is_error {
        return Err("Claude returned an error result".into());
    }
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
        error: None,
        usage: vec![LedgerUsage {
            input,
            cache_read: usage.cache_read_input_tokens,
            cache_write: usage.cache_creation_input_tokens,
            output: usage.output_tokens,
            cache_write_reported: true,
        }],
    })
}
