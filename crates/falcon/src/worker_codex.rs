use std::{
    error::Error,
    io::Write,
    path::Path,
    process::{ChildStdin, Stdio},
};

use serde_json::{Value, json};

use crate::{
    core::{Response, Usage},
    supervisor::Supervised,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn send(stdin: &mut ChildStdin, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdin, value)?;
    writeln!(stdin)?;
    stdin.flush()?;
    Ok(())
}

fn next(server: &mut Supervised) -> Result<Value> {
    match server.next_line()? {
        Some(line) => Ok(serde_json::from_str(&line)?),
        None => Err("Codex app server stopped or timed out before completing the request".into()),
    }
}

fn result_for(server: &mut Supervised, id: i64) -> Result<Value> {
    loop {
        let value = next(server)?;
        if value["id"] == id {
            if !value["error"].is_null() {
                return Err(format!("Codex app server request failed: {}", value["error"]).into());
            }
            return Ok(value["result"].clone());
        }
        if !value["method"].is_null() && !value["id"].is_null() {
            return Err("Codex app server requested an unsupported interaction".into());
        }
    }
}

/// Token totals reported so far: input, cache read, cache write if known, output.
type Totals = (i64, i64, Option<i64>, i64);

fn ledger_usage((input, cache_read, cache_write, output): Totals) -> Vec<Usage> {
    vec![Usage {
        input,
        cache_read,
        cache_write: cache_write.unwrap_or(0),
        output,
        cache_write_reported: cache_write.is_some(),
        input_interpreted: false,
    }]
}

pub(crate) fn run(
    command: Option<&Path>,
    cwd: &Path,
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
    mcp: Option<&crate::core::McpServer>,
) -> Result<Response> {
    // `cwd` is the Falcon root; a sandboxed session starts and writes only in
    // the sandbox's working directory.
    let sandbox = crate::sandbox::Policy::for_worker(cwd, "codex")?;
    let sandbox = sandbox.as_ref();
    let cwd = sandbox.map_or(cwd, |policy| policy.workspace.as_path());
    let mut spawn =
        crate::supervisor::command(command.unwrap_or(Path::new("codex")), timeout, sandbox)?;
    spawn
        .args(["app-server", "-c", "model_provider=\"openai\""])
        .args(mcp.into_iter().flat_map(|server| {
            // Per-run overrides; Codex's own config.toml is never edited. TOML
            // basic strings and JSON strings share the escapes used here.
            let command = Value::from(server.command.to_string_lossy().into_owned());
            [
                "-c".to_owned(),
                format!("mcp_servers.falcon.command={command}"),
                "-c".to_owned(),
                format!(
                    "mcp_servers.falcon.args={}",
                    Value::from(server.args.clone())
                ),
            ]
        }))
        .current_dir(cwd)
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit());
    // Dropping the server stops its whole process group, also on protocol errors.
    let mut server = Supervised::spawn(spawn, timeout)?;
    let mut stdin = server.take_stdin().ok_or("missing Codex stdin")?;
    send(
        &mut stdin,
        &json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"falcon","title":"Falcon","version":env!("CARGO_PKG_VERSION")},"capabilities":null}}),
    )?;
    result_for(&mut server, 1)?;
    send(&mut stdin, &json!({"method":"initialized"}))?;
    send(
        &mut stdin,
        &json!({"id":2,"method":"thread/start","params":{"model":model,"modelProvider":"openai","cwd":cwd.canonicalize()?,"developerInstructions":instructions,"approvalPolicy":"never","sandbox":"read-only","ephemeral":true}}),
    )?;
    let started = result_for(&mut server, 2)?;
    let thread_id = started["thread"]["id"]
        .as_str()
        .ok_or("Codex thread id missing")?;
    let resolved_model = started["model"].as_str().ok_or("Codex model missing")?;
    send(
        &mut stdin,
        &json!({"id":3,"method":"turn/start","params":{"threadId":thread_id,"input":[{"type":"text","text":prompt,"text_elements":[]}]}}),
    )?;
    let mut answer: Option<String> = None;
    let mut usage: Option<Totals> = None;
    match turn(&mut server, thread_id, &mut answer, &mut usage) {
        Ok(Some(failure)) if failure.quota => Ok(Response {
            // A quota refusal may come before any work, so usage can be absent.
            text: answer.unwrap_or_default(),
            model: Some(resolved_model.to_owned()),
            error: Some(failure.message),
            usage: usage.map(ledger_usage).unwrap_or_default(),
            quota_exhausted: true,
            overage: false,
        }),
        Ok(failure) => {
            let error = failure.map(|failure| failure.message);
            let totals = match (usage, &error) {
                (Some(totals), _) => totals,
                (None, Some(error)) => return Err(error.clone().into()),
                (None, None) => return Err("Codex completed without token usage".into()),
            };
            Ok(Response {
                text: if error.is_some() {
                    answer.unwrap_or_default()
                } else {
                    answer.ok_or("Codex completed without an answer")?
                },
                model: Some(resolved_model.to_owned()),
                error,
                usage: ledger_usage(totals),
                quota_exhausted: false,
                overage: false,
            })
        }
        // Tokens already reported were paid for: keep them even when the turn breaks.
        Err(error) => match usage {
            Some(totals) => Ok(Response {
                text: answer.unwrap_or_default(),
                model: Some(resolved_model.to_owned()),
                error: Some(error.to_string()),
                usage: ledger_usage(totals),
                quota_exhausted: false,
                overage: false,
            }),
            None => Err(error),
        },
    }
}

/// Why a Codex turn ended without completing.
struct Failure {
    message: String,
    /// The subscription limit or a rate limit refused the turn.
    quota: bool,
}

/// Quota signals in `codexErrorInfo` (app-server schema of codex-cli 0.173.0):
/// `usageLimitExceeded`, `rateLimitExceeded`, or any variant carrying HTTP 429.
fn is_quota(info: &Value) -> bool {
    match info {
        Value::String(kind) => matches!(kind.as_str(), "usageLimitExceeded" | "rateLimitExceeded"),
        Value::Object(variants) => variants
            .values()
            .any(|detail| detail["httpStatusCode"] == 429),
        _ => false,
    }
}

/// Follows one turn until `turn/completed`; returns the turn failure, if any.
fn turn(
    server: &mut Supervised,
    thread_id: &str,
    answer: &mut Option<String>,
    usage: &mut Option<Totals>,
) -> Result<Option<Failure>> {
    let mut turn_id: Option<String> = None;
    loop {
        let event = next(server)?;
        if event["id"] == 3 {
            if !event["error"].is_null() {
                return Err(format!("Codex turn/start failed: {}", event["error"]).into());
            }
            turn_id = Some(
                event["result"]["turn"]["id"]
                    .as_str()
                    .ok_or("Codex turn id missing")?
                    .to_owned(),
            );
            continue;
        }
        if !event["id"].is_null() && !event["method"].is_null() {
            return Err("Codex app server requested an unsupported interaction".into());
        }
        let p = &event["params"];
        if p["threadId"].as_str() != Some(thread_id) {
            continue;
        }
        #[cfg(feature = "telegram")]
        if event["method"] == "item/agentMessage/delta"
            && let Some(text) = p["delta"].as_str()
        {
            crate::telegram_progress::emit(text);
        }
        match event["method"].as_str() {
            Some("item/completed")
                if p["item"]["type"] == "agentMessage"
                    && (p["item"]["phase"].is_null() || p["item"]["phase"] == "final_answer") =>
            {
                *answer = p["item"]["text"].as_str().map(str::to_owned);
            }
            Some("thread/tokenUsage/updated") => {
                let t = &p["tokenUsage"]["total"];
                let get = |key| {
                    t[key]
                        .as_i64()
                        .ok_or_else(|| format!("Codex usage missing {key}"))
                };
                *usage = Some((
                    get("inputTokens")?,
                    get("cachedInputTokens")?,
                    t["cacheWriteInputTokens"].as_i64(),
                    get("outputTokens")?,
                ));
            }
            Some("turn/completed") => {
                if turn_id.as_deref() != p["turn"]["id"].as_str() {
                    return Err("Codex turn id mismatch".into());
                }
                return Ok((p["turn"]["status"] != "completed").then(|| Failure {
                    message: format!("Codex turn failed: {}", p["turn"]["error"]),
                    quota: is_quota(&p["turn"]["error"]["codexErrorInfo"]),
                }));
            }
            _ => {}
        }
    }
}
