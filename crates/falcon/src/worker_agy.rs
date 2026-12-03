use std::{
    collections::BTreeMap,
    error::Error,
    path::Path,
    process::{Command, Stdio},
};

use serde_json::Value;

use crate::core::{Response, Usage};

/// Launches one complete Antigravity agent task through its official CLI.
pub(crate) fn run(
    binary: Option<&Path>,
    model: &str,
    instructions: &str,
    prompt: &str,
) -> Result<Response, Box<dyn Error>> {
    let task = format!("Agent instructions:\n{instructions}\n\nUser request:\n{prompt}");
    let mut command = Command::new(binary.unwrap_or_else(|| Path::new("agy")));
    command.args(["-p", &task, "--output-format", "stream-json"]);
    command
        .args(["--print-timeout", "120s"])
        .stdin(Stdio::null());
    if model != "default" {
        command.args(["--model", model]);
    }
    let output = command.output()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|event| {
                if event["event"].as_str() == Some("result") {
                    event["result"]["error"].as_str().map(str::to_owned)
                } else {
                    None
                }
            });
        return Err(format!(
            "agy exited unsuccessfully: {}{}",
            output.status,
            error
                .map(|message| format!(": {message}"))
                .unwrap_or_default()
        )
        .into());
    }
    let stream = std::str::from_utf8(&output.stdout)?;
    let mut usage = BTreeMap::new();
    let mut response = None;
    for line in stream.lines().filter(|line| !line.trim().is_empty()) {
        let event: Value = serde_json::from_str(line)?;
        match event.get("event").and_then(Value::as_str) {
            Some("step_update") => {
                let step = &event["step_update"];
                if step["state"].as_str() == Some("DONE") && step.get("usage").is_some() {
                    let index = step["step_index"]
                        .as_u64()
                        .ok_or("agy usage step has no index")?;
                    if usage.contains_key(&index) {
                        return Err("agy duplicated a usage step".into());
                    }
                    let values = &step["usage"];
                    let required = |key| -> Result<i64, Box<dyn Error>> {
                        values[key]
                            .as_i64()
                            .filter(|value| *value >= 0)
                            .ok_or_else(|| format!("agy usage missing or invalid {key}").into())
                    };
                    let input = required("input_tokens")?;
                    let cache_read = required("cache_read_tokens")?;
                    if cache_read > input {
                        return Err("agy cache read exceeds input".into());
                    }
                    let cache_write = values
                        .get("cache_write_tokens")
                        .map(|_| required("cache_write_tokens"))
                        .transpose()?;
                    if cache_write.is_some_and(|value| value > input - cache_read) {
                        return Err("agy cache write exceeds input".into());
                    }
                    usage.insert(
                        index,
                        Usage {
                            input,
                            cache_read,
                            cache_write: cache_write.unwrap_or(0),
                            output: required("output_tokens")?,
                            cache_write_reported: cache_write.is_some(),
                        },
                    );
                }
            }
            Some("result") => {
                let result = &event["result"];
                if result["status"].as_str() != Some("SUCCESS") {
                    return Err("agy task failed".into());
                }
                response = Some(
                    result["response"]
                        .as_str()
                        .ok_or("agy result has no response")?
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    if usage.is_empty() {
        return Err("agy did not report per-step usage".into());
    }
    Ok(Response {
        text: response.ok_or("agy did not report a final result")?,
        usage: usage.into_values().collect(),
    })
}
