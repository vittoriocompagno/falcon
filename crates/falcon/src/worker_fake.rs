use std::{error::Error, fs, path::Path};

use serde::Deserialize;

use crate::core::{Response, Usage};

#[derive(Deserialize)]
struct Fixture {
    response: String,
    input: i64,
    cache_read: i64,
    cache_write: i64,
    output: i64,
    #[serde(default)]
    delay_ms: u64,
    #[serde(default)]
    quota_exhausted: bool,
}

pub(crate) fn run(
    path: &Path,
    _instructions: &str,
    _prompt: &str,
) -> Result<Response, Box<dyn Error>> {
    let fixture: Fixture = toml::from_str(&fs::read_to_string(path)?)?;
    std::thread::sleep(std::time::Duration::from_millis(fixture.delay_ms));
    if fixture.input < 0
        || fixture.cache_read < 0
        || fixture.cache_write < 0
        || fixture.output < 0
        || fixture
            .cache_read
            .checked_add(fixture.cache_write)
            .is_none_or(|sum| sum > fixture.input)
    {
        return Err("invalid token counts in fake worker fixture".into());
    }
    Ok(Response {
        text: fixture.response,
        model: None,
        error: fixture
            .quota_exhausted
            .then(|| "fake worker quota exhausted".to_owned()),
        quota_exhausted: fixture.quota_exhausted,
        overage: false,
        usage: vec![Usage {
            input: fixture.input,
            cache_read: fixture.cache_read,
            cache_write: fixture.cache_write,
            output: fixture.output,
            cache_write_reported: true,
            input_interpreted: false,
        }],
    })
}
