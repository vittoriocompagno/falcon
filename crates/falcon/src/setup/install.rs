use super::{Result, configure_environment, executable_on_path};
use std::{
    fmt::Write as _,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read},
    path::Path,
    process::Command,
};

const COMPOSE: &str = r#"services:
  searxng:
    image: docker.io/searxng/searxng:2026.12.1-21ec6283b@sha256:d33fb80abb0cfc1fcb131d2d6eb85f9de0db11c6b0c37b173f2131611cc5566e
    restart: unless-stopped
    ports:
      - "127.0.0.1:8888:8080"
    environment:
      FORCE_OWNERSHIP: "false"
    volumes:
      - ./settings.yml:/etc/searxng/settings.yml:ro
      - cache:/var/cache/searxng
volumes:
  cache:
"#;

pub(super) fn dependencies(root: &Path) -> Result<()> {
    let packages: Vec<_> = [
        ("memtwig", "memtwig/tap/memtwig"),
        ("keytwig", "memtwig/tap/keytwig"),
    ]
    .into_iter()
    .filter_map(|(name, package)| (!executable_on_path(name)).then_some(package))
    .collect();
    if !packages.is_empty() && !executable_on_path("brew") {
        return Err(
            "Homebrew is needed to install missing twig binaries. See docs/first-run.md.".into(),
        );
    }
    if !executable_on_path("docker") {
        return Err(
            "Docker with Compose is needed to install SearXNG. See docs/first-run.md.".into(),
        );
    }
    if !packages.is_empty() {
        println!("Installing missing twig binaries with Homebrew.");
        let mut brew = Command::new("brew");
        configure_environment(&mut brew, Some("HOMEBREW_"));
        let status = brew.arg("install").args(packages).status()?;
        if !status.success() {
            return Err("Homebrew failed to install the twig binaries.".into());
        }
    }

    let dir = root.join("searxng");
    let mut hasher = DefaultHasher::new();
    root.canonicalize()?.hash(&mut hasher);
    let compose = format!("name: falcon-search-{:016x}\n{COMPOSE}", hasher.finish());
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&dir) {
        Ok(()) => {
            if let Err(error) = write_assets(&dir, &compose) {
                if let Err(cleanup) = fs::remove_dir_all(&dir) {
                    eprintln!("falcon: could not clean up incomplete SearXNG settings: {cleanup}");
                }
                return Err(error);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read_to_string(dir.join("compose.yaml")).as_deref().ok()
                != Some(compose.as_str())
                || !dir.join("settings.yml").is_file()
            {
                return Err(
                    "searxng already exists with different settings. Use a new directory.".into(),
                );
            }
        }
        Err(error) => return Err(error.into()),
    }
    println!("Starting SearXNG on 127.0.0.1:8888 with Docker Compose.");
    let mut docker = Command::new("docker");
    configure_environment(&mut docker, Some("DOCKER_"));
    let status = docker
        .args(["compose", "--file"])
        .arg(dir.join("compose.yaml"))
        .args(["up", "-d"])
        .status()?;
    if !status.success() {
        return Err(
            "SearXNG did not start. Check Docker Compose and port 8888, then retry.".into(),
        );
    }
    Ok(())
}

fn write_assets(dir: &Path, compose: &str) -> Result<()> {
    let mut random = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let mut key = String::new();
    for byte in random {
        write!(key, "{byte:02x}")?;
    }
    fs::write(
        dir.join("settings.yml"),
        format!(
            "use_default_settings: true\nserver:\n  secret_key: '{key}'\nsearch:\n  formats: [html, json]\n"
        ),
    )?;
    fs::write(dir.join("compose.yaml"), compose)?;
    Ok(())
}
