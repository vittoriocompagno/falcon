use std::{
    error::Error,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Stdio},
};

use serde_json::{Value, json};

use crate::core::{Response, Usage};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Ensure a protocol failure never leaves an orphan app-server process.
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        crate::supervisor::kill_group(&mut self.0);
    }
}

fn send(stdin: &mut ChildStdin, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdin, value)?;
    writeln!(stdin)?;
    stdin.flush()?;
    Ok(())
}

fn next(reader: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err("Codex app server exited before completing the request".into());
    }
    Ok(serde_json::from_str(&line)?)
}

fn result_for(reader: &mut impl BufRead, id: i64) -> Result<Value> {
    loop {
        let value = next(reader)?;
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

pub(crate) fn run(
    command: Option<&Path>,
    cwd: &Path,
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
) -> Result<Response> {
    let mut server = Server(
        crate::supervisor::command(command.unwrap_or(Path::new("codex")), timeout)?
            .args(["app-server", "-c", "model_provider=\"openai\""])
            .current_dir(cwd)
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_BASE_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let mut stdin = server.0.stdin.take().ok_or("missing Codex stdin")?;
    let mut stdout = BufReader::new(server.0.stdout.take().ok_or("missing Codex stdout")?);
    send(
        &mut stdin,
        &json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"falcon","title":"Falcon","version":env!("CARGO_PKG_VERSION")},"capabilities":null}}),
    )?;
    result_for(&mut stdout, 1)?;
    send(&mut stdin, &json!({"method":"initialized"}))?;
    send(
        &mut stdin,
        &json!({"id":2,"method":"thread/start","params":{"model":model,"modelProvider":"openai","cwd":cwd.canonicalize()?,"developerInstructions":instructions,"approvalPolicy":"never","sandbox":"read-only","ephemeral":true}}),
    )?;
    let started = result_for(&mut stdout, 2)?;
    let thread_id = started["thread"]["id"]
        .as_str()
        .ok_or("Codex thread id missing")?;
    let resolved_model = started["model"].as_str().ok_or("Codex model missing")?;
    send(
        &mut stdin,
        &json!({"id":3,"method":"turn/start","params":{"threadId":thread_id,"input":[{"type":"text","text":prompt,"text_elements":[]}]}}),
    )?;
    let mut turn_id: Option<String> = None;
    let mut answer: Option<String> = None;
    let mut usage: Option<(i64, i64, Option<i64>, i64)> = None;
    loop {
        let event = next(&mut stdout)?;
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
        match event["method"].as_str() {
            Some("item/completed")
                if p["item"]["type"] == "agentMessage"
                    && (p["item"]["phase"].is_null() || p["item"]["phase"] == "final_answer") =>
            {
                answer = p["item"]["text"].as_str().map(str::to_owned);
            }
            Some("thread/tokenUsage/updated") => {
                let t = &p["tokenUsage"]["total"];
                let get = |key| {
                    t[key]
                        .as_i64()
                        .ok_or_else(|| format!("Codex usage missing {key}"))
                };
                usage = Some((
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
                let error = if p["turn"]["status"] != "completed" {
                    Some(format!("Codex turn failed: {}", p["turn"]["error"]))
                } else {
                    None
                };
                let (input, cache_read, cache_write, output) =
                    usage.ok_or("Codex completed without token usage")?;
                return Ok(Response {
                    text: if error.is_some() {
                        answer.unwrap_or_default()
                    } else {
                        answer.ok_or("Codex completed without an answer")?
                    },
                    model: Some(resolved_model.to_owned()),
                    error,
                    usage: vec![Usage {
                        input,
                        cache_read,
                        cache_write: cache_write.unwrap_or(0),
                        output,
                        cache_write_reported: cache_write.is_some(),
                    }],
                });
            }
            _ => {}
        }
    }
}
