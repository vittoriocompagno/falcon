//! Static site publication to Cloudflare Pages, exposed as the `site_publish` tool.
//!
//! Publishing needs the user's yes: without `confirmed = true` the tool only
//! checks the folder and returns the plan, telling the model to ask the user.
//! The upload itself is not wired yet: until a Cloudflare account is chosen the
//! tool never sends anything anywhere. The API token would come only from the
//! environment variable named in `[sites] api_token_env`, injected by keytwig.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::mcp::{Context, Outcome, Tool};

const DEFAULT_MAX_FILES: usize = 1_000;
const DEFAULT_MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Files listed in the plan; the rest are counted.
const PLAN_LINES: usize = 20;
/// Extensions of static files a site may contain.
const STATIC_EXTENSIONS: &[&str] = &[
    "html",
    "htm",
    "css",
    "js",
    "mjs",
    "map",
    "json",
    "txt",
    "xml",
    "webmanifest",
    "svg",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "pdf",
    "mp3",
    "mp4",
    "webm",
];
/// Cloudflare Pages control files without an extension.
const CONTROL_FILES: &[&str] = &["_headers", "_redirects"];

const TOOLS: &[Tool] = &[Tool {
    name: "site_publish",
    summary: "",
    description: |_| {
        "Plan publishing a static site folder of the Falcon root to Cloudflare Pages; publish only after the user's ok.".into()
    },
    schema: || json!({"type":"object","properties":{"dir":{"type":"string"},"confirmed":{"type":"boolean"}},"required":["dir"]}),
    call: publish,
    extra: false,
}];

pub(crate) fn tools() -> &'static [Tool] {
    TOOLS
}

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    sites: Settings,
}

/// The `[sites]` section of `falcon.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    cloudflare_account: Option<String>,
    /// Name of the environment variable holding the API token, never the token.
    api_token_env: Option<String>,
    /// Cloudflare Pages project; defaults to the folder name.
    project: Option<String>,
    #[serde(default = "default_max_files")]
    max_files: usize,
    #[serde(default = "default_max_bytes")]
    max_bytes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cloudflare_account: None,
            api_token_env: None,
            project: None,
            max_files: DEFAULT_MAX_FILES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

fn default_max_files() -> usize {
    DEFAULT_MAX_FILES
}

fn default_max_bytes() -> u64 {
    DEFAULT_MAX_BYTES
}

fn settings(root: &Path) -> Result<Settings, String> {
    let text = fs::read_to_string(root.join("falcon.toml")).map_err(|e| e.to_string())?;
    let config: Config = toml::from_str(&text).map_err(|e| format!("falcon.toml: {e}"))?;
    Ok(config.sites)
}

/// The site folder: a relative path of plain components, with no symlink on the way.
fn site_dir(root: &Path, dir: &str) -> Result<PathBuf, String> {
    let relative = Path::new(dir);
    let plain = relative
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if dir.is_empty() || !plain || relative.components().next().is_none() {
        return Err(format!(
            "dir {dir:?} must be a subfolder of your working directory, like \"site\""
        ));
    }
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        let meta = fs::symlink_metadata(&path).map_err(|_| format!("{dir} is missing"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a symlink", path.display()));
        }
    }
    if !path.is_dir() {
        return Err(format!("{dir} is not a folder"));
    }
    Ok(path)
}

/// Every file of the site as (relative path, bytes), sorted, within the caps.
fn site_files(dir: &Path, settings: &Settings) -> Result<Vec<(String, u64)>, String> {
    let mut files = Vec::new();
    let mut total: u64 = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let relative = path
                .strip_prefix(dir)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                return Err(format!("{relative} is a symlink; sites hold plain files"));
            }
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if !meta.is_file() || !is_static(&path) {
                return Err(format!(
                    "{relative} is not a static file (allowed: {}, _headers, _redirects; no hidden files)",
                    STATIC_EXTENSIONS.join(", ")
                ));
            }
            total = total.saturating_add(meta.len());
            files.push((relative, meta.len()));
            if files.len() > settings.max_files {
                return Err(format!(
                    "more than {} files (max_files in [sites])",
                    settings.max_files
                ));
            }
            if total > settings.max_bytes {
                return Err(format!(
                    "more than {} bytes (max_bytes in [sites])",
                    settings.max_bytes
                ));
            }
        }
    }
    if files.is_empty() {
        return Err("the folder has no files to publish".into());
    }
    files.sort();
    Ok(files)
}

fn is_static(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if CONTROL_FILES.contains(&name) {
        return true;
    }
    !name.starts_with('.')
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| STATIC_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

fn publish(context: &Context, arguments: &Value) -> Outcome {
    let dir = arguments["dir"]
        .as_str()
        .ok_or("missing string argument: dir")?;
    let confirmed = match &arguments["confirmed"] {
        Value::Null => false,
        value => value.as_bool().ok_or("confirmed must be true or false")?,
    };
    let settings = settings(&context.root)?;
    // The worker's files: a sandboxed worker's working directory, never the
    // Falcon root it cannot see.
    let path = site_dir(&context.workdir, dir)?;
    let files = site_files(&path, &settings)?;
    let bytes: u64 = files.iter().map(|(_, size)| size).sum();
    let project = settings.project.as_deref().unwrap_or_else(|| {
        Path::new(dir)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(dir)
    });
    let mut plan = vec![format!(
        "Plan: publish {dir} to Cloudflare Pages project {project}: {} files, {bytes} bytes.",
        files.len()
    )];
    plan.extend(
        files
            .iter()
            .take(PLAN_LINES)
            .map(|(name, size)| format!("{name} {size}")),
    );
    if files.len() > PLAN_LINES {
        plan.push(format!("... and {} more", files.len() - PLAN_LINES));
    }
    if !confirmed {
        plan.push(
            "Not published. Ask the user with ask_user whether to publish this plan; only after they say yes, call site_publish again with confirmed = true."
                .into(),
        );
        return Ok(plan.join("\n"));
    }
    let missing: Vec<&str> = [
        ("cloudflare_account", settings.cloudflare_account.is_none()),
        ("api_token_env", settings.api_token_env.is_none()),
    ]
    .into_iter()
    .filter_map(|(name, absent)| absent.then_some(name))
    .collect();
    if !missing.is_empty() {
        return Err(format!(
            "cannot publish: [sites] in falcon.toml needs cloudflare_account and api_token_env (missing: {}); nothing was published",
            missing.join(", ")
        ));
    }
    if let Some(variable) = &settings.api_token_env
        && std::env::var_os(variable).is_none()
    {
        return Err(format!(
            "cannot publish: {variable} is not set; inject the Cloudflare API token with keytwig. nothing was published"
        ));
    }
    Err(format!(
        "cannot publish to account {}: the Cloudflare Pages upload is not implemented yet; nothing was published",
        settings.cloudflare_account.as_deref().unwrap_or_default()
    ))
}
