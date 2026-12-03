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
) -> Result<Response, Box<dyn Error>> {
    let mut command = crate::supervisor::command(std::path::Path::new("claude"), timeout)?;
    command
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
    while let Some(line) = worker.next_line()? {
        if line.trim().is_empty() {
            continue;
        }
        let event: serde_json::Value = serde_json::from_str(&line)?;
        if event.get("type").and_then(|v| v.as_str()) == Some("result") {
            if result.is_some() {
                return Err("Claude emitted multiple result events".into());
            }
            result = Some(serde_json::from_value::<ResultEvent>(event)?);
        }
    }
    let output = worker.finish();
    let stderr = &output.stderr;
    let result = result.ok_or_else(|| {
        io::Error::other(format!(
            "Claude result event missing ({}){stderr}",
            output.describe()
        ))
    })?;
    let error = if result.is_error || !output.success() {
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
