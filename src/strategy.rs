//! Strategy manifests (TACTIC_FORMAT.md §3): a strategy is a directory of
//! tactics plus a `strategy.toml` manifest naming the tactics the analyst
//! may build the flow from (and the optional ones it may add on the fly).

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

/// A parsed `strategy.toml` manifest.
#[derive(Debug, Deserialize)]
pub struct Strategy {
    pub strategy: Header,
}

/// The `[strategy]` table: identity plus the tactic lists. `description`
/// is part of the schema (TACTIC_FORMAT.md §3); the analyst's prompt will
/// consume it when flows are assembled.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub struct Header {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Tactics the analyst builds the flow from.
    #[serde(default)]
    pub tactics: Vec<String>,
    /// Tactics the analyst may attach on the fly.
    #[serde(default)]
    pub optional_tactics: Vec<String>,
}

impl Strategy {
    pub fn id(&self) -> &str {
        &self.strategy.id
    }

    /// All tactic ids the manifest references (required + optional).
    pub fn referenced_tactics(&self) -> impl Iterator<Item = &str> {
        self.strategy
            .tactics
            .iter()
            .chain(self.strategy.optional_tactics.iter())
            .map(String::as_str)
    }
}

/// Loads `strategy.toml` from a strategy directory.
pub fn load(dir: &Path) -> Result<Strategy> {
    let path = dir.join("strategy.toml");
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read the strategy manifest {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid strategy manifest {}", path.display()))
}

/// Parses and validates a manifest.
pub fn parse(text: &str) -> Result<Strategy> {
    let strategy: Strategy = toml::from_str(text).context("failed to parse the manifest")?;
    if strategy.strategy.id.is_empty() {
        anyhow::bail!("strategy.id is empty");
    }
    if strategy.strategy.title.is_empty() {
        anyhow::bail!("strategy `{}`: title is empty", strategy.strategy.id);
    }
    Ok(strategy)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
[strategy]
id          = "bugfix"
title       = "Bug fix — full cycle"
description = "Reproduction, report, search, fix, verification, push."
tactics     = ["fix_bug", "write_tests"]
optional_tactics = ["redis_optimization"]
"#;

    #[test]
    fn manifest_parses() {
        let strategy = parse(MANIFEST).unwrap();
        assert_eq!(strategy.id(), "bugfix");
        assert_eq!(strategy.strategy.title, "Bug fix — full cycle");
        assert_eq!(strategy.strategy.description, "Reproduction, report, search, fix, verification, push.");
        assert_eq!(strategy.strategy.tactics, ["fix_bug", "write_tests"]);
        assert_eq!(strategy.referenced_tactics().collect::<Vec<_>>(), ["fix_bug", "write_tests", "redis_optimization"]);
    }

    #[test]
    fn lists_default_to_empty() {
        let strategy = parse("[strategy]\nid = \"s\"\ntitle = \"S\"\n").unwrap();
        assert!(strategy.strategy.tactics.is_empty());
        assert!(strategy.referenced_tactics().next().is_none());
    }

    #[test]
    fn empty_id_is_rejected() {
        let error = parse("[strategy]\nid = \"\"\ntitle = \"S\"\n").unwrap_err();
        assert!(error.to_string().contains("id is empty"));
    }

    #[test]
    fn empty_title_is_rejected() {
        let error = parse("[strategy]\nid = \"s\"\ntitle = \"\"\n").unwrap_err();
        assert!(error.to_string().contains("title is empty"));
    }

    #[test]
    fn missing_file_is_an_error() {
        let error = load(Path::new("/nonexistent/automaton-strategy")).unwrap_err();
        assert!(error.to_string().contains("strategy manifest"));
    }
}
