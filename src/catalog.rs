//! The tactic catalog: the built-in tactics (compiled into the binary,
//! PLAN.md decision 2), the user tactics directory (decision 3), and the
//! strategy directory. The analyst selects from this catalog (GRILLING 4.2).

use std::path::Path;

use anyhow::{Context, Result};

use crate::strategy;
use crate::strategy::Strategy;
use crate::tactic::{self, Tactic};

/// The built-in tactics, compiled into the binary (MAIN.md MVP item 6).
pub const BUILT_IN_FIX_BUG: &str = include_str!("../tactics/fix_bug.toml");

/// A catalog entry: one parsed tactic.
#[derive(Debug)]
struct Entry {
    tactic: Tactic,
}

/// The tactic catalog a session works from. On an id collision the later
/// source wins: strategy directory > user directory > built-in.
#[derive(Debug, Default)]
pub struct Catalog {
    entries: Vec<Entry>,
}

impl Catalog {
    /// Builds the production catalog: the built-ins, the user tactics
    /// directory, and — when a strategy directory is given — the strategy's
    /// tactics plus manifest validation (every referenced tactic must
    /// resolve).
    pub fn load(strategy_dir: Option<&Path>) -> Result<Catalog> {
        let strategy = match strategy_dir {
            Some(dir) => Some(
                strategy::load(dir)
                    .with_context(|| format!("failed to load the strategy from {}", dir.display()))?,
            ),
            None => None,
        };
        Catalog::build(
            user_tactics_dir().as_deref(),
            strategy_dir,
            strategy.as_ref(),
        )
    }

    /// Assembles the catalog from the given directories (the testable core
    /// of [`Catalog::load`]).
    fn build(
        user_dir: Option<&Path>,
        strategy_dir: Option<&Path>,
        strategy: Option<&Strategy>,
    ) -> Result<Catalog> {
        let mut entries = vec![Entry {
            tactic: tactic::parse(BUILT_IN_FIX_BUG)
                .context("the built-in fix_bug tactic failed to parse")?,
        }];

        if let Some(dir) = user_dir {
            scan_dir(dir, &mut entries, None);
        }

        if let Some(dir) = strategy_dir {
            scan_dir(dir, &mut entries, Some("strategy.toml"));
        }
        if let Some(strategy) = strategy {
            // Every tactic the manifest references must resolve somewhere.
            for id in strategy.referenced_tactics() {
                if !entries.iter().any(|entry| entry.tactic.tactic.id == id) {
                    anyhow::bail!(
                        "strategy `{}` references tactic `{}`, which is not available \
                         (built-in, user directory, or strategy directory)",
                        strategy.id(),
                        id
                    );
                }
            }
        }

        // Later sources win on an id collision: keep the last entry per id.
        let mut deduped: Vec<Entry> = Vec::with_capacity(entries.len());
        for entry in entries.into_iter().rev() {
            let id = &entry.tactic.tactic.id;
            if !deduped.iter().any(|kept| &kept.tactic.tactic.id == id) {
                deduped.push(entry);
            }
        }
        deduped.reverse();
        Ok(Catalog { entries: deduped })
    }

    /// The tactic with the given id.
    pub fn get(&self, id: &str) -> Option<&Tactic> {
        self.entries
            .iter()
            .find(|entry| entry.tactic.tactic.id == id)
            .map(|entry| &entry.tactic)
    }

    /// The metadata listing for the analyst's task (GRILLING 4.2: name,
    /// description, when applicable, parameters).
    pub fn listing(&self) -> String {
        let mut listing = String::new();
        for entry in &self.entries {
            let header = &entry.tactic.tactic;
            listing.push_str(&format!(
                "- `{}` — {}. Applies when: {}.\n",
                header.id, header.description, header.applies_when
            ));
            let mut inputs: Vec<_> = entry.tactic.inputs.iter().collect();
            inputs.sort_by_key(|(name, _)| name.as_str());
            for (name, input) in inputs {
                // Surface the default so the analyst knows the input
                // needs no question when one is declared.
                let default = input
                    .default
                    .as_ref()
                    .map(|value| format!(", default: {value}"))
                    .unwrap_or_default();
                listing.push_str(&format!(
                    "    input `{name}` (type {}, required: {}{default}): {}\n",
                    input.kind, input.required, input.description
                ));
            }
        }
        listing
    }
}

/// The user tactics directory: `<config>/automaton/tactics` (PLAN.md
/// decision 3; the dirs crate — XDG_CONFIG_HOME or ~/.config on Linux,
/// Application Support on macOS, RoamingAppData on Windows).
pub fn user_tactics_dir() -> Option<std::path::PathBuf> {
    crate::config::automaton_config_dir().map(|dir| dir.join("tactics"))
}

/// Scans a directory for tactic files (`*.toml`, sorted); broken files are
/// reported and skipped so one bad file cannot kill the session. A missing
/// directory is simply empty.
fn scan_dir(dir: &Path, entries: &mut Vec<Entry>, exclude: Option<&str>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    paths.sort();
    for path in paths {
        if let Some(exclude) = exclude {
            if path.file_name().is_some_and(|name| name == exclude) {
                continue;
            }
        }
        match tactic::load(&path) {
            Ok(tactic) => entries.push(Entry { tactic }),
            Err(error) => eprintln!("catalog: skipping {}: {error:#}", path.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("automaton_catalog_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const CUSTOM: &str = r#"
[tactic]
id    = "custom"
title = "Custom"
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

    #[test]
    fn built_in_fix_bug_parses() {
        let tactic = tactic::parse(BUILT_IN_FIX_BUG).unwrap();
        assert_eq!(tactic.tactic.id, "fix_bug");
        assert_eq!(tactic.state.len(), 4);
        assert_eq!(tactic.inputs.len(), 3);
        assert!(tactic.inputs.contains_key("repo_root"));
    }

    #[test]
    fn catalog_contains_built_in_and_user_tactics() {
        let user = temp_dir("basic");
        std::fs::write(user.join("custom.toml"), CUSTOM).unwrap();
        std::fs::write(user.join("broken.toml"), "not a tactic").unwrap(); // skipped
        let catalog = Catalog::build(Some(&user), None, None).unwrap();
        assert!(catalog.get("fix_bug").is_some());
        assert!(catalog.get("custom").is_some());
        std::fs::remove_dir_all(&user).unwrap();
    }

    #[test]
    fn user_tactic_overrides_built_in_on_id_collision() {
        let user = temp_dir("collision");
        std::fs::write(user.join("fix_bug.toml"), CUSTOM.replace("custom", "fix_bug")).unwrap();
        let catalog = Catalog::build(Some(&user), None, None).unwrap();
        assert_eq!(catalog.get("fix_bug").unwrap().tactic.title, "Custom");
        std::fs::remove_dir_all(&user).unwrap();
    }

    #[test]
    fn strategy_tactics_resolve_and_manifest_is_validated() {
        let strategy_dir = temp_dir("strategy");
        std::fs::write(
            strategy_dir.join("strategy.toml"),
            "[strategy]\nid = \"s\"\ntitle = \"S\"\ntactics = [\"fix_bug\", \"extra\"]\n",
        )
        .unwrap();
        std::fs::write(
            strategy_dir.join("extra.toml"),
            CUSTOM.replace("custom", "extra"),
        )
        .unwrap();
        let strategy = strategy::load(&strategy_dir).unwrap();
        let catalog = Catalog::build(None, Some(&strategy_dir), Some(&strategy)).unwrap();
        assert!(catalog.get("fix_bug").is_some());
        assert!(catalog.get("extra").is_some());
        // strategy.toml itself is not scanned as a tactic.
        assert!(catalog.get("strategy").is_none());
        std::fs::remove_dir_all(&strategy_dir).unwrap();
    }

    #[test]
    fn unresolvable_manifest_reference_is_an_error() {
        let strategy = strategy::parse("[strategy]\nid = \"s\"\ntitle = \"S\"\ntactics = [\"nowhere\"]\n").unwrap();
        let error = Catalog::build(None, None, Some(&strategy)).unwrap_err();
        assert!(error.to_string().contains("nowhere"), "unexpected: {error:#}");
    }

    #[test]
    fn listing_mentions_ids_and_inputs() {
        let catalog = Catalog::build(None, None, None).unwrap();
        let listing = catalog.listing();
        assert!(listing.contains("`fix_bug`"));
        assert!(listing.contains("input `repo_root`"));
        assert!(listing.contains("required: true"));
    }
}
