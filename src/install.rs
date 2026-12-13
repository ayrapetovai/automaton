//! `automaton install <url|path>` (GRILLING 6.6): fetch or read a tactic,
//! validate it, and save it into the user tactics directory; the catalog
//! picks it up on the next run.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::catalog;
use crate::tactic;

pub async fn run(source: &str) -> Result<()> {
    let dir = catalog::user_tactics_dir()
        .context("this platform has no user config directory for tactics")?;
    install_into(source, &dir).await
}

/// The testable core: install the tactic from `source` (an http(s) URL or a
/// local file) into `dir` as `<tactic-id>.toml`. An invalid tactic is never
/// written.
pub async fn install_into(source: &str, dir: &Path) -> Result<()> {
    let text = if source.starts_with("http://") || source.starts_with("https://") {
        fetch(source).await?
    } else {
        std::fs::read_to_string(source)
            .with_context(|| format!("failed to read {source}"))?
    };
    // Validate before writing: an invalid tactic is never installed.
    let tactic = tactic::parse(&text).context("the source is not a valid tactic")?;
    // The tactic id becomes the file name (TACTIC_FORMAT.md: ids are latin
    // snake_case); refuse anything that could escape the directory — a
    // malicious tactic must not write arbitrary paths.
    let id = &tactic.tactic.id;
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!(
            "the tactic id `{id}` is not safe as a file name \
             (expected latin letters, digits, `_`, `-`)"
        );
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create {}", dir.display()))?;
    let path = dir.join(format!("{id}.toml"));
    std::fs::write(&path, &text)
        .with_context(|| format!("failed to write {}", path.display()))?;
    println!(
        "installed tactic `{}` → {}",
        tactic.tactic.id,
        path.display()
    );
    Ok(())
}

/// A total fetch timeout: a tactic is a small file, so there is no reason to
/// wait forever.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The hard size cap of a fetched tactic — an untrusted URL must not be able
/// to stream unboundedly into memory.
const MAX_TACTIC_BYTES: usize = 1024 * 1024;

async fn fetch(url: &str) -> Result<String> {
    use futures::StreamExt;
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .context("failed to build the HTTP client")?;
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to fetch {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{url} returned {status}");
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("failed to read the response body")?;
        if bytes.len() + chunk.len() > MAX_TACTIC_BYTES {
            bail!("{url} returned more than {MAX_TACTIC_BYTES} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).context("the fetched tactic is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TACTIC: &str = r#"
[tactic]
id    = "installed_demo"
title = "Installed"
entry = "start"

[[state]]
id    = "start"
title = "Start"
kind  = "task"
goal  = "Do it."

[[transition]]
from = "start"
to   = "done"
"#;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("automaton_install_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn local_file_is_validated_and_saved() {
        let dir = temp_dir("local");
        let source = dir.join("demo.toml");
        std::fs::write(&source, TACTIC).unwrap();
        install_into(source.to_str().unwrap(), &dir).await.unwrap();
        assert!(dir.join("installed_demo.toml").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn invalid_tactic_is_never_written() {
        let dir = temp_dir("invalid");
        let source = dir.join("bad.toml");
        std::fs::write(&source, "not a tactic").unwrap();
        assert!(install_into(source.to_str().unwrap(), &dir).await.is_err());
        let written: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(written, ["bad.toml"]); // only the source, nothing installed
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn an_id_that_cannot_be_a_file_name_is_rejected() {
        // A malicious tactic id must not write outside the tactics directory.
        // The layout (base/tactics + base/evil.toml) keeps even an escaped
        // write (`../escaped` → base/escaped.toml) inside the test's own
        // temp tree, so the test is hermetic under mutation too.
        let base = temp_dir("escape");
        let dir = base.join("tactics");
        std::fs::create_dir_all(&dir).unwrap();
        let source = base.join("evil.toml");
        std::fs::write(&source, TACTIC.replace("installed_demo", "../escaped")).unwrap();
        assert!(install_into(source.to_str().unwrap(), &dir).await.is_err());
        assert!(!base.join("escaped.toml").exists());
        let written: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(written.is_empty(), "nothing may be installed: {written:?}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn missing_local_file_is_an_error() {
        let dir = temp_dir("missing");
        assert!(install_into("/nonexistent/automaton-tactic.toml", &dir).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
