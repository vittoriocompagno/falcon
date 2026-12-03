use std::{collections::BTreeMap, error::Error, path::Path, process::Stdio};

use serde_json::Value;

use crate::{
    core::{Response, Usage},
    supervisor::Supervised,
};

/// Launches one complete Antigravity agent task through its official CLI.
pub(crate) fn run(
    binary: Option<&Path>,
    model: &str,
    instructions: &str,
    prompt: &str,
    timeout: u64,
    sandbox: Option<&crate::sandbox::Policy>,
) -> Result<Response, Box<dyn Error>> {
    let task = format!("Agent instructions:\n{instructions}\n\nUser request:\n{prompt}");
    let mut command =
        crate::supervisor::command(binary.unwrap_or_else(|| Path::new("agy")), timeout, sandbox)?;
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
        .args(["--print-timeout", &format!("{}s", print_timeout(timeout))])
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    if model != "default" {
        command.args(["--model", model]);
    }
    let mut worker = Supervised::spawn(command, timeout)?;
    let mut steps: BTreeMap<u64, Step> = BTreeMap::new();
    let mut response = None;
    let mut errors: Vec<String> = Vec::new();
    while let Some(line) = worker.next_line()? {
        if line.trim().is_empty() {
            continue;
        }
        let event: Value = match serde_json::from_str(&line) {
            Ok(event) => event,
            Err(parse_error) => {
                errors.push(format!("invalid agy event: {parse_error}"));
                continue;
            }
        };
        match event.get("event").and_then(Value::as_str) {
            Some("step_update") => {
                let step = &event["step_update"];
                if step["state"].as_str() != Some("DONE") || step.get("usage").is_none() {
                    continue;
                }
                let Some(index) = step["step_index"].as_u64() else {
                    errors.push("agy usage step has no index; its usage is not counted".into());
                    continue;
                };
                if steps.contains_key(&index) {
                    errors.push(format!(
                        "agy repeated usage for step {index}; repeat not counted"
                    ));
                    continue;
                }
                match Step::parse(&step["usage"]) {
                    Ok(parsed) => {
                        steps.insert(index, parsed);
                    }
                    Err(problem) => errors.push(format!(
                        "agy step {index} usage invalid ({problem}); step not counted"
                    )),
                }
            }
            Some("result") => {
                let result = &event["result"];
                if result["status"].as_str() != Some("SUCCESS") {
                    errors.push(
                        result["error"]
                            .as_str()
                            .unwrap_or("agy task failed")
                            .to_owned(),
                    );
                } else {
                    match result["response"].as_str() {
                        Some(text) => response = Some(text.to_owned()),
                        None => errors.push("agy result has no response".into()),
                    }
                }
            }
            _ => {}
        }
    }
    let output = worker.finish();
    if !output.success() && errors.is_empty() {
        errors.push(format!(
            "agy exited unsuccessfully: {}{}",
            output.describe(),
            output.stderr
        ));
    }
    if response.is_none() && errors.is_empty() {
        errors.push("agy did not report a final result".to_owned());
    }
    let quota_exhausted = response.is_none() && reports_quota(&output.stderr);
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    if steps.is_empty() && quota_exhausted {
        // Refused before any work: nothing to count, the next worker may take over.
        return Ok(Response {
            text: String::new(),
            model: None,
            usage: Vec::new(),
            error: Some(error.unwrap_or_else(|| "agy quota exhausted".into())),
            quota_exhausted,
            overage: false,
        });
    }
    if steps.is_empty() {
        return Err(error
            .unwrap_or_else(|| "agy did not report per-step usage".into())
            .into());
    }
    Ok(Response {
        text: response.unwrap_or_default(),
        model: None,
        usage: ledger_usage(model, steps.into_values().collect()),
        error,
        quota_exhausted,
        overage: false,
    })
}

/// Usage of one agy step as reported, before Falcon decides what input means.
struct Step {
    input: i64,
    cache_read: i64,
    cache_write: Option<i64>,
    output: i64,
}

impl Step {
    fn parse(values: &Value) -> Result<Self, String> {
        let required = |key: &str| {
            values[key]
                .as_i64()
                .filter(|value| *value >= 0)
                .ok_or_else(|| format!("missing or invalid {key}"))
        };
        let cache_write = match values.get("cache_write_tokens") {
            Some(_) => Some(required("cache_write_tokens")?),
            None => None,
        };
        Ok(Self {
            input: required("input_tokens")?,
            cache_read: required("cache_read_tokens")?,
            cache_write,
            output: required("output_tokens")?,
        })
    }

    fn cache(&self) -> i64 {
        self.cache_read
            .saturating_add(self.cache_write.unwrap_or(0))
    }
}

/// Decides, once per turn, whether agy's `input_tokens` already contains the cache.
///
/// Claude models served through agy follow the Anthropic convention: input excludes
/// cache reads and writes, so every step is rebuilt as input + cache. For other
/// models (Gemini, not yet confirmed on a real turn) input is taken as inclusive,
/// unless one step reports more cache than input: that is impossible for an
/// inclusive count, so the whole turn is rebuilt the same way. Rebuilt rows are
/// marked `input_interpreted` in the ledger.
fn ledger_usage(model: &str, steps: Vec<Step>) -> Vec<Usage> {
    let excluded =
        model.starts_with("claude-") || steps.iter().any(|step| step.cache() > step.input);
    steps
        .into_iter()
        .map(|step| Usage {
            input: if excluded {
                step.input.saturating_add(step.cache())
            } else {
                step.input
            },
            cache_read: step.cache_read,
            cache_write: step.cache_write.unwrap_or(0),
            output: step.output,
            cache_write_reported: step.cache_write.is_some(),
            input_interpreted: excluded,
        })
        .collect()
}

/// agy gets a shorter own timeout so it can stop cleanly before the supervisor kills it.
fn print_timeout(timeout: u64) -> u64 {
    timeout.saturating_sub((timeout / 10).clamp(1, 30)).max(1)
}

/// agy 1.5.23 reports an exhausted subscription on stderr as
/// `AGY_ERROR: {"status":"RESOURCE_EXHAUSTED","error_code":429,...}`.
fn reports_quota(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.trim_start()
            .strip_prefix("AGY_ERROR:")
            .and_then(|json| serde_json::from_str::<Value>(json.trim()).ok())
            .is_some_and(|error| {
                error["status"] == "RESOURCE_EXHAUSTED" || error["error_code"] == 429
            })
    })
}
