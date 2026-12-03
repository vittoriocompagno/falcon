use std::{
    error::Error,
    io::{self, Write},
    process::Stdio,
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
    timeout: u64,
) -> Result<Response, Box<dyn Error>> {
    let mut child = crate::supervisor::command(std::path::Path::new("claude"), timeout)?
        .args([
            "-p",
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = child
        .stdin
        .take()
        .ok_or("Claude stdin unavailable")?
        .write_all(prompt.as_bytes());
    if let Err(error) = write {
        crate::supervisor::kill_group(&mut child);
        return Err(error.into());
    }
    let output = child.wait_with_output()?;
    let text = std::str::from_utf8(&output.stdout)?;
    let mut result = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let event: serde_json::Value = serde_json::from_str(line)?;
        if event.get("type").and_then(|v| v.as_str()) == Some("result") {
            if result.is_some() {
                return Err("Claude emitted multiple result events".into());
            }
            result = Some(serde_json::from_value::<ResultEvent>(event)?);
        }
    }
    let stderr = stderr_tail(&output.stderr);
    let result = result.ok_or_else(|| {
        io::Error::other(format!(
            "Claude result event missing ({}){stderr}",
            output.status
        ))
    })?;
    let error = if result.is_error || !output.status.success() {
        Some(format!(
            "Claude returned an error result ({}){stderr}",
            output.status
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
        error,
        usage: vec![LedgerUsage {
            input,
            cache_read: usage.cache_read_input_tokens,
            cache_write: usage.cache_creation_input_tokens,
            output: usage.output_tokens,
            cache_write_reported: true,
        }],
    })
}

const STDERR_TAIL_BYTES: usize = 2048;

/// Last part of the CLI stderr, bounded so a noisy worker cannot flood the error.
fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut start = text.len().saturating_sub(STDERR_TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(": {}", &text[start..])
}
