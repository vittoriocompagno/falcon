use std::{collections::BTreeMap, error::Error, path::Path, process::Stdio};

use serde_json::Value;

use crate::core::{Response, Usage};

/// Launches one complete Antigravity agent task through its official CLI.
pub(crate) fn run(
    binary: Option<&Path>,
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
) -> Result<Response, Box<dyn Error>> {
    let task = format!("Agent instructions:\n{instructions}\n\nUser request:\n{prompt}");
    let mut command =
        crate::supervisor::command(binary.unwrap_or_else(|| Path::new("agy")), timeout)?;
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.ends_with("_API_KEY")
            || upper.ends_with("_AUTH_TOKEN")
            || upper.ends_with("_ACCESS_TOKEN")
            || upper.ends_with("_BASE_URL")
            || matches!(
                upper.as_str(),
                "GOOGLE_APPLICATION_CREDENTIALS"
                    | "GOOGLE_CLOUD_PROJECT"
                    | "GOOGLE_CLOUD_LOCATION"
                    | "GOOGLE_GENAI_USE_VERTEXAI"
            )
        {
            command.env_remove(name);
        }
    }
    command.args(["-p", &task, "--output-format", "stream-json"]);
    command
        .args(["--print-timeout", &format!("{timeout}s")])
        .stdin(Stdio::null());
    if model != "default" {
        command.args(["--model", model]);
    }
    let output = command.output()?;
    let stream = String::from_utf8_lossy(&output.stdout);
    let mut usage = BTreeMap::new();
    let mut response = None;
    let mut error = None;
    for line in stream.lines().filter(|line| !line.trim().is_empty()) {
        let parsed: Result<(), Box<dyn Error>> = (|| {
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
                        error = Some(
                            result["error"]
                                .as_str()
                                .unwrap_or("agy task failed")
                                .to_owned(),
                        );
                    } else {
                        response = Some(
                            result["response"]
                                .as_str()
                                .ok_or("agy result has no response")?
                                .to_owned(),
                        );
                    }
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(parse_error) = parsed {
            error = Some(format!("invalid agy event: {parse_error}"));
            break;
        }
    }
    if !output.status.success() && error.is_none() {
        error = Some(format!("agy exited unsuccessfully: {}", output.status));
    }
    if response.is_none() && error.is_none() {
        error = Some("agy did not report a final result".to_owned());
    }
    if usage.is_empty() {
        return Err(error
            .unwrap_or_else(|| "agy did not report per-step usage".into())
            .into());
    }
    Ok(Response {
        text: response.unwrap_or_default(),
        model: None,
        usage: usage.into_values().collect(),
        error,
    })
}
