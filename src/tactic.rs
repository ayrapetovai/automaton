use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

/// Built-in terminal states (DESIGN.md §3): DONE and ABORTED.
pub const DONE: &str = "done";
pub const ABORTED: &str = "aborted";

/// A tactic: states + transitions + gates in one TOML file
/// (TACTIC_FORMAT.md).
#[derive(Debug, Clone, Deserialize)]
pub struct Tactic {
    pub tactic: Header,
    #[serde(default)]
    pub inputs: HashMap<String, InputParam>,
    /// `[[state]]` entries.
    #[serde(default)]
    pub state: Vec<State>,
    /// `[[transition]]` entries.
    #[serde(default)]
    pub transition: Vec<Transition>,
}

/// Schema-faithful mirror of the `[tactic]` header; `version` and
/// `applies_when` are consumed by versioning checks and the analyst
/// (stage 5).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Header {
    pub id: String,
    #[serde(default = "default_version")]
    pub version: u32,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Text for the analyst's catalog: when the tactic applies.
    #[serde(default)]
    pub applies_when: String,
    pub entry: String,
}

fn default_version() -> u32 {
    1
}

/// A typed tactic input parameter, filled in by the analyst or the user;
/// the metadata fields are consumed by the analyst (stage 5).
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct InputParam {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    /// Fallback value used when neither the user (`--input`) nor the
    /// analyst supplies one; activation seeds it into the resolved
    /// inputs (TACTIC_FORMAT.md).
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub description: String,
}

/// Seeds the tactic's input defaults into the resolved inputs map: a key
/// that is already present (`--input` value, the analyst's parameter)
/// wins; a missing key falls back to its input's `default`, if any.
pub fn seed_defaults(
    inputs: &HashMap<String, InputParam>,
    resolved: &mut HashMap<String, String>,
) {
    for (name, input) in inputs {
        if let Some(value) = &input.default {
            resolved.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct State {
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// task | user | terminal.
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub goal: String,
}

fn default_kind() -> String {
    "task".to_string()
}

impl State {
    pub fn is_terminal(&self) -> bool {
        self.kind == "terminal"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Transition {
    pub from: String,
    pub to: String,
    /// `[[transition.gate]]` entries; several gates = AND.
    #[serde(default)]
    pub gate: Vec<Gate>,
}

/// Schema-faithful mirror of the `[[transition.gate]]` entries; gate
/// execution (PLAN.md stage 4) reads name, cwd, timeout_sec, env, check,
/// server, tool, required.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Gate {
    /// The harness executes the command itself; success = rc == 0.
    Command {
        name: String,
        command: String,
        /// May reference `{inputs.*}` (resolved at gate execution, stage 4).
        #[serde(default)]
        cwd: Option<String>,
        /// Default 300 s at gate execution (stage 4).
        #[serde(default)]
        timeout_sec: Option<u64>,
        #[serde(default)]
        env: Option<HashMap<String, String>>,
    },
    /// Gate subagent verdict on the checkpoint (stage 4).
    Llm { name: String, check: String },
    /// Cross-check against the journal: the required MCP tool must have been
    /// called in the current state (stage 4+).
    Mcp {
        name: String,
        server: String,
        tool: String,
        #[serde(default)]
        required: bool,
    },
    /// Analyst-confirmed work gate: the analyst subagent (with `read_file`)
    /// verifies the criterion against the actual files the LLM wrote in the
    /// current state — the journal's work record, not a repository search.
    Check { name: String, check: String },
}

/// Loads a tactic from a TOML file and validates its structure.
pub fn load(path: &Path) -> Result<Tactic> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read tactic file {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid tactic file {}", path.display()))
}

/// Parses a tactic from a TOML string, validates it, and normalizes
/// references to the built-in terminals to their canonical ids.
pub fn parse(text: &str) -> Result<Tactic> {
    let tactic: Tactic = toml::from_str(text).context("failed to parse the tactic")?;
    validate(&tactic).map_err(anyhow::Error::msg)?;
    let mut tactic = tactic;
    normalize(&mut tactic);
    Ok(tactic)
}

/// Structural validation of a tactic (MVP item 4: validation of transition
/// admissibility at the schema level).
pub fn validate(tactic: &Tactic) -> Result<(), String> {
    let header = &tactic.tactic;
    if header.id.is_empty() {
        return Err("tactic.id is empty".to_string());
    }
    if header.title.is_empty() {
        return Err(format!("tactic `{}`: title is empty", header.id));
    }
    if header.entry.is_empty() {
        return Err(format!("tactic `{}`: entry state is not set", header.id));
    }

    let mut state_ids: Vec<&str> = Vec::new();
    for state in &tactic.state {
        if state.id.is_empty() {
            return Err(format!("tactic `{}`: a state has an empty id", header.id));
        }
        if state.id.eq_ignore_ascii_case(DONE) || state.id.eq_ignore_ascii_case(ABORTED) {
            return Err(format!(
                "tactic `{}`: state id `{}` is reserved for the built-in terminal",
                header.id, state.id
            ));
        }
        if !matches!(state.kind.as_str(), "task" | "user" | "terminal") {
            return Err(format!(
                "tactic `{}`: state `{}` has unknown kind `{}`",
                header.id, state.id, state.kind
            ));
        }
        if state_ids.contains(&state.id.as_str()) {
            return Err(format!(
                "tactic `{}`: duplicate state id `{}`",
                header.id, state.id
            ));
        }
        state_ids.push(&state.id);
    }

    if !state_ids.contains(&header.entry.as_str()) {
        return Err(format!(
            "tactic `{}`: entry state `{}` is not declared",
            header.id, header.entry
        ));
    }

    for (name, input) in &tactic.inputs {
        if !matches!(input.kind.as_str(), "string" | "path" | "number" | "bool") {
            return Err(format!(
                "tactic `{}`: input `{}` has unknown type `{}`",
                header.id, name, input.kind
            ));
        }
    }

    for transition in &tactic.transition {
        for endpoint in [transition.from.as_str(), transition.to.as_str()] {
            let known = endpoint.eq_ignore_ascii_case(DONE)
                || endpoint.eq_ignore_ascii_case(ABORTED)
                || state_ids.contains(&endpoint);
            if !known {
                return Err(format!(
                    "tactic `{}`: transition `{}` → `{}` references undeclared state `{}`",
                    header.id, transition.from, transition.to, endpoint
                ));
            }
        }
        for gate in &transition.gate {
            match gate {
                Gate::Command { command, .. } if command.trim().is_empty() => {
                    return Err(format!(
                        "tactic `{}`: a command gate has an empty command",
                        header.id
                    ));
                }
                Gate::Llm { check, .. } if check.trim().is_empty() => {
                    return Err(format!(
                        "tactic `{}`: an llm gate has an empty check",
                        header.id
                    ));
                }
                Gate::Mcp { server, tool, .. } if server.is_empty() || tool.is_empty() => {
                    return Err(format!(
                        "tactic `{}`: an mcp gate misses server or tool",
                        header.id
                    ));
                }
                Gate::Check { check, .. } if check.trim().is_empty() => {
                    return Err(format!(
                        "tactic `{}`: a check gate has an empty check",
                        header.id
                    ));
                }
                _ => {}
            }
        }
    }

    // Every non-terminal state must have at least one outgoing transition.
    for state_id in &state_ids {
        let state = tactic
            .state
            .iter()
            .find(|state| state.id == *state_id)
            .expect("state ids were collected above");
        if state.is_terminal() {
            continue;
        }
        if !tactic.transition.iter().any(|t| t.from == *state_id) {
            return Err(format!(
                "tactic `{}`: state `{}` has no outgoing transitions",
                header.id, state_id
            ));
        }
    }

    Ok(())
}

/// Normalizes references to the built-in terminals to their canonical ids.
fn normalize(tactic: &mut Tactic) {
    for transition in &mut tactic.transition {
        if transition.to.eq_ignore_ascii_case(DONE) {
            transition.to = DONE.to_string();
        } else if transition.to.eq_ignore_ascii_case(ABORTED) {
            transition.to = ABORTED.to_string();
        }
    }
}

/// The full `fix_bug` tactic (the TACTIC_FORMAT.md example, completed with
/// all states declared); test fixture and the seed for the built-in tactic.
#[cfg(test)]
pub const FIX_BUG: &str = r#"
[tactic]
id          = "fix_bug"
version     = 1
title       = "Fix a bug"
description = "Reproduce the bug, fix it, verify it, report."
applies_when = "There is a bug report or a reproducible failure."
entry       = "reproduce"

[inputs.bug_report]
type        = "string"
required    = true
description = "Bug report text or reproduction steps."

[inputs.repo_root]
type        = "path"
required    = true

[[state]]
id    = "reproduce"
title = "Reproduce the bug"
kind  = "task"
goal  = "Find and run a scenario that reproduces the bug."

[[state]]
id    = "report"
title = "Write the reproduction report"
kind  = "task"
goal  = "Describe the scenario and the observed failure."

[[state]]
id    = "fix"
title = "Fix the code"
kind  = "task"
goal  = "Fix the root cause with a minimal change."

[[state]]
id    = "verify"
title = "Verify the fix"
kind  = "task"
goal  = "Run the tests and confirm the fix."

[[transition]]
from = "reproduce"
to   = "report"

  [[transition.gate]]
  type    = "command"
  name    = "repro_exists"
  command = "test -f repro.log"
  cwd     = "{inputs.repo_root}"
  timeout_sec = 120

[[transition]]
from = "report"
to   = "fix"

[[transition]]
from  = "fix"
to    = "verify"

  [[transition.gate]]
  type   = "llm"
  name   = "fix_sensible"
  check  = "Is the change minimal and targeting the root cause?"

[[transition]]
from = "verify"
to   = "done"

  [[transition.gate]]
  type     = "mcp"
  name     = "mcp_used"
  server   = "semantic-memory"
  tool     = "code_search"
  required = true
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_parses_and_validates() {
        let tactic = parse(FIX_BUG).unwrap();
        assert_eq!(tactic.tactic.id, "fix_bug");
        assert_eq!(tactic.tactic.version, 1);
        assert_eq!(tactic.state.len(), 4);
        assert_eq!(tactic.transition.len(), 4);
        assert_eq!(tactic.inputs.len(), 2);
        assert!(tactic.inputs["bug_report"].required);
        // Gates of all three types parsed.
        assert!(matches!(
            &tactic.transition[0].gate[0],
            Gate::Command {
                timeout_sec: Some(120),
                cwd: Some(cwd),
                ..
            } if cwd == "{inputs.repo_root}"
        ));
        assert!(matches!(tactic.transition[2].gate[0], Gate::Llm { .. }));
        assert!(matches!(
            tactic.transition[3].gate[0],
            Gate::Mcp {
                required: true,
                ..
            }
        ));
    }

    #[test]
    fn check_gate_parses_and_an_empty_check_is_rejected() {
        const TACTIC: &str = r#"
[tactic]
id    = "check_demo"
title = "check demo"
entry = "work"

[[state]]
id    = "work"
title = "work"
goal  = "do the work"

[[transition]]
from = "work"
to   = "done"

  [[transition.gate]]
  type  = "check"
  name  = "every_line_commented"
  check = "every line carries its language's single-line comment"
"#;
        let tactic = parse(TACTIC).unwrap();
        match &tactic.transition[0].gate[0] {
            Gate::Check { name, check } => {
                assert_eq!(name, "every_line_commented");
                assert!(check.contains("single-line comment"));
            }
            other => panic!("unexpected gate: {other:?}"),
        }

        let empty = TACTIC.replace(
            "check = \"every line carries its language's single-line comment\"",
            "check = \"   \"",
        );
        let error = parse(&empty).unwrap_err().to_string();
        assert!(
            error.contains("a check gate has an empty check"),
            "unexpected: {error}"
        );
    }

    #[test]
    fn load_from_file() {
        let dir = std::env::temp_dir().join(format!("automaton_tactic_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tactic.toml");
        std::fs::write(&path, FIX_BUG).unwrap();
        let tactic = load(&path).unwrap();
        assert_eq!(tactic.tactic.id, "fix_bug");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(load(Path::new("/nonexistent/automaton-tactic.toml")).is_err());
    }

    #[test]
    fn manual_test_tactics_load() {
        // The shipped manual-test tactics must stay valid tactic files.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manual-test");
        for (file, id) in [
            ("fix_calc_bug.toml", "fix_calc_bug"),
            ("comment_every_line.toml", "comment_every_line"),
        ] {
            let tactic = load(&dir.join(file)).unwrap_or_else(|e| panic!("{file}: {e:#}"));
            assert_eq!(tactic.tactic.id, id);
        }
    }

    #[test]
    fn input_default_parses() {
        let tactic = parse(
            r#"
[tactic]
id    = "t"
title = "Minimal"
entry = "a"

[inputs.x]
type    = "string"
default = "d"

[[state]]
id = "a"

[[transition]]
from = "a"
to   = "done"
"#,
        )
        .unwrap();
        assert_eq!(tactic.inputs["x"].default.as_deref(), Some("d"));
        // An input without `default` keeps None (no fallback).
        let tactic = parse(
            r#"
[tactic]
id    = "t"
title = "Minimal"
entry = "a"

[inputs.x]
type = "string"

[[state]]
id = "a"

[[transition]]
from = "a"
to   = "done"
"#,
        )
        .unwrap();
        assert_eq!(tactic.inputs["x"].default, None);
    }

    #[test]
    fn seed_defaults_fills_missing_and_keeps_explicit() {
        let mut inputs = HashMap::new();
        inputs.insert(
            "repo_root".to_string(),
            InputParam {
                kind: "path".to_string(),
                required: false,
                default: Some(".".to_string()),
                description: String::new(),
            },
        );
        inputs.insert(
            "token".to_string(),
            InputParam {
                kind: "string".to_string(),
                required: true,
                default: None,
                description: String::new(),
            },
        );
        // A missing key falls back to its default ...
        let mut resolved = HashMap::new();
        seed_defaults(&inputs, &mut resolved);
        assert_eq!(resolved.get("repo_root").map(String::as_str), Some("."));
        // ... an input without a default is left alone ...
        assert!(!resolved.contains_key("token"));
        // ... and an already-present value (explicit --input or the
        // analyst's) is never overwritten.
        resolved.insert("repo_root".to_string(), "/elsewhere".to_string());
        seed_defaults(&inputs, &mut resolved);
        assert_eq!(resolved.get("repo_root").map(String::as_str), Some("/elsewhere"));
    }

    #[test]
    fn normalize_maps_builtin_terminals() {
        let mut tactic = parse(FIX_BUG).unwrap();
        tactic.transition[3].to = "DONE".to_string();
        normalize(&mut tactic);
        assert_eq!(tactic.transition[3].to, DONE);
    }

    fn rejects(toml_text: &str, needle: &str) {
        let tactic = toml::from_str::<Tactic>(toml_text).expect("parse");
        let error = validate(&tactic).unwrap_err();
        assert!(error.contains(needle), "expected `{needle}` in: {error}");
    }

    #[test]
    fn unknown_transition_target_is_rejected() {
        let text = FIX_BUG.replace("to   = \"report\"", "to   = \"nowhere\"");
        rejects(&text, "nowhere");
    }

    #[test]
    fn duplicate_state_id_is_rejected() {
        let text = format!("{FIX_BUG}\n[[state]]\nid = \"fix\"\n");
        rejects(&text, "duplicate state id");
    }

    #[test]
    fn unknown_state_kind_is_rejected() {
        let text = FIX_BUG.replace("kind  = \"task\"", "kind = \"magic\"");
        rejects(&text, "unknown kind");
    }

    #[test]
    fn reserved_state_id_is_rejected() {
        let text = format!("{FIX_BUG}\n[[state]]\nid = \"done\"\n");
        rejects(&text, "reserved");
    }

    #[test]
    fn entry_must_be_declared() {
        let text = FIX_BUG.replace("entry       = \"reproduce\"", "entry = \"nowhere\"");
        rejects(&text, "entry state");
    }

    #[test]
    fn dead_end_state_is_rejected() {
        let text = FIX_BUG.replace("[[transition]]\nfrom = \"report\"\nto   = \"fix\"", "");
        rejects(&text, "no outgoing transitions");
    }

    #[test]
    fn undeclared_transition_source_is_rejected() {
        let text = FIX_BUG.replace(
            "[[transition]]\nfrom = \"report\"\nto   = \"fix\"",
            "[[transition]]\nfrom = \"report-absent\"\nto   = \"fix\"",
        );
        rejects(&text, "undeclared state");
    }

    #[test]
    fn unknown_input_type_is_rejected() {
        let text = FIX_BUG.replace("type        = \"string\"", "type = \"magic\"");
        rejects(&text, "unknown type");
    }

    #[test]
    fn unknown_gate_type_fails_parsing() {
        let text = FIX_BUG.replace("type    = \"command\"", "type = \"magic\"");
        assert!(toml::from_str::<Tactic>(&text).is_err());
    }

    #[test]
    fn missing_required_field_fails_parsing() {
        let text = FIX_BUG.replace("entry       = \"reproduce\"", "");
        assert!(toml::from_str::<Tactic>(&text).is_err());
    }
}