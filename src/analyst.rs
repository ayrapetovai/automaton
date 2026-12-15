//! The analyst subagent (DESIGN.md §7, GRILLING step 4): tactic selection
//! from the catalog and work-report checking. One mechanism — a copy of the
//! session context, a task, a mandatory JSON format (one NUDGE, then an
//! error).
//!
//! Rights (GRILLING 4.1): read-only in the project, writes only inside the
//! temp directory. Command execution is NOT offered to the analyst in the
//! MVP — a shell cannot be confined to read-only without OS-level
//! sandboxing (deferred; see PLAN.md).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::catalog::Catalog;
use crate::config::Config;
use crate::llm::client::Client;
use crate::llm::types::{Message, ToolCall, ToolDef};
use crate::subagent;
use crate::tools;

/// The tools the analyst may call: read anywhere (reading the project is
/// allowed), write only inside the temp directory (checked per call).
fn analyst_tools() -> Vec<ToolDef> {
    tools::tool_defs()
        .into_iter()
        .filter(|def| matches!(def.function.name.as_str(), "read_file" | "write_file"))
        .collect()
}

/// Hard cap on the analyst's tool rounds (a backstop against runaways).
const MAX_ROUNDS: usize = 25;

/// The reminder sent once when the analyst answer did not match the
/// required format.
const NUDGE: &str = "\
Your previous response did not match the required format. Respond with ONLY
the JSON object described in the task: no prose, no code fences.";

/// Whether `path` resolves inside the system temp directory (the analyst's
/// only writable area, GRILLING 4.1). Relative paths resolve against the
/// current directory; `..` segments are normalized away lexically.
pub fn is_within_temp(path: &str) -> bool {
    let temp = std::env::temp_dir();
    let Ok(temp) = temp.canonicalize() else {
        return false;
    };
    let candidate = Path::new(path);
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(candidate),
            Err(_) => return false,
        }
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    // The raw and the canonical temp dir both count (they may differ behind
    // a symlink, e.g. /tmp → /private/tmp on macOS).
    normalized.starts_with(&temp) || normalized.starts_with(temp)
}

/// Executes one analyst tool call; writes outside the temp directory are
/// refused.
fn run_tool(call: &ToolCall) -> String {
    let args: serde_json::Value = match serde_json::from_str(&call.function.arguments) {
        Ok(value) => value,
        Err(error) => return format!("error: invalid tool arguments: {error}"),
    };
    match call.function.name.as_str() {
        "read_file" => match tools::arg_str(&args, "path") {
            Ok(path) => match tools::read_file(path) {
                Ok(content) => content,
                Err(error) => format!("error: {error:#}"),
            },
            Err(error) => format!("error: {error:#}"),
        },
        "write_file" => {
            let path = match tools::arg_str(&args, "path") {
                Ok(path) => path,
                Err(error) => return format!("error: {error:#}"),
            };
            if !is_within_temp(path) {
                return format!(
                    "error: the analyst may write only inside the temp directory \
                     ({}); `{path}` was NOT written",
                    std::env::temp_dir().display()
                );
            }
            match tools::arg_str(&args, "content") {
                Ok(content) => match tools::write_file(path, content) {
                    Ok(message) => message,
                    Err(error) => format!("error: {error:#}"),
                },
                Err(error) => format!("error: {error:#}"),
            }
        }
        other => format!("error: unknown tool `{other}`"),
    }
}

/// Runs the analyst: the session context plus the task; the analyst may
/// call its restricted tools until it answers the mandatory JSON format
/// (one NUDGE on mismatch, then an error — the unified subagent mechanism).
pub async fn run(
    client: &Client,
    config: &Config,
    context: &[Message],
    task: &str,
) -> Result<serde_json::Value> {
    let mut messages = context.to_vec();
    messages.push(Message::User {
        content: task.to_string(),
    });
    let tools = analyst_tools();
    let mut nudged = false;

    for _ in 0..MAX_ROUNDS {
        let reply = client
            .chat_with_tools(&config.analyst_model, &messages, &tools)
            .await?;
        let (content, calls) = match &reply {
            Message::Assistant { content, tool_calls } => (
                content.clone(),
                tool_calls.clone().unwrap_or_default(),
            ),
            _ => (None, Vec::new()),
        };

        if !calls.is_empty() {
            messages.push(reply);
            for call in &calls {
                let result = run_tool(call);
                messages.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: result,
                });
            }
            continue;
        }

        let text = content.unwrap_or_default();
        match subagent::extract_json(&text) {
            Ok(value) => return Ok(value),
            Err(_) if !nudged => {
                nudged = true;
                messages.push(reply);
                messages.push(Message::User {
                    content: NUDGE.to_string(),
                });
            }
            Err(error) => {
                return Err(error).context("the analyst response did not match the required format")
            }
        }
    }
    anyhow::bail!("the analyst did not produce a verdict within {MAX_ROUNDS} rounds")
}

/// The analyst's proposal (GRILLING 4.2): one tactic + parameters +
/// justification. The MVP flow carries one tactic instance at a time.
#[derive(Debug, Deserialize)]
pub struct Proposal {
    pub tactic: String,
    #[serde(default)]
    pub parameters: HashMap<String, String>,
    #[serde(default)]
    pub justification: String,
}

/// Asks the analyst to choose a tactic from the catalog for the session
/// context (GRILLING 4.2).
pub async fn select(
    client: &Client,
    config: &Config,
    context: &[Message],
    catalog: &Catalog,
) -> Result<Proposal> {
    let task = format!(
        "You are the automaton analyst. Choose the tactic that fits the \
         user's request, based on the repository context in the session.\n\n\
         Tactic catalog:\n{}\n\
         Respond with ONLY a JSON object, no prose, no code fences:\n\
         {{\n  \
           \"tactic\": \"<tactic id, or empty string if none applies>\",\n  \
           \"parameters\": {{\"<input name>\": \"<value>\"}},\n  \
           \"justification\": \"<why this tactic fits>\"\n\
         }}\n\
         \"parameters\" must cover every required input of the chosen tactic; \
         infer values from the repository context (paths, test commands).",
        catalog.listing()
    );
    let value = run(client, config, context, &task).await?;
    serde_json::from_value(value).context("the analyst proposal does not match the required format")
}

/// The work-report verdict (TACTIC_FORMAT.md 1a).
#[derive(Debug, Deserialize)]
pub struct ReportVerdict {
    /// Whether the report matches the actual project state.
    pub matches: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub discrepancies: Vec<String>,
}

/// Checks a work report: the analyst cross-checks the report's claims
/// against the actual project files (TACTIC_FORMAT.md 1a). `situation`
/// describes the state, the report, and the transition's gates (built by
/// the gate evaluator).
pub async fn check_report(
    client: &Client,
    config: &Config,
    context: &[Message],
    situation: &str,
) -> Result<ReportVerdict> {
    let task = format!(
        "You are the automaton analyst. Check the work report of the main LLM \
         against the actual project files.\n\n{situation}\n\
         Verify the report's claims with the tools (read the files it \
         mentions). Respond with ONLY a JSON object, no prose, no code \
         fences:\n\
         {{\n  \
           \"matches\": <true if the report matches reality, otherwise false>,\n  \
           \"reason\": \"<1-2 sentences>\",\n  \
           \"discrepancies\": [\"<each claim that does not hold>\"]\n\
         }}"
    );
    let value = run(client, config, context, &task).await?;
    serde_json::from_value(value).context("the report verdict does not match the required format")
}

/// Checks the work performed in the current state against a `check` gate
/// criterion: the analyst opens every file the LLM wrote (the situation
/// lists them) and verifies the criterion against the actual file
/// contents — the result of the work, not the report about it.
pub async fn check_work(
    client: &Client,
    config: &Config,
    context: &[Message],
    situation: &str,
) -> Result<ReportVerdict> {
    let task = format!(
        "You are the automaton analyst. A gate demands of the work just \
         performed by the main LLM:\n\n{situation}\n\
         Open every file listed under \"Files the LLM wrote\" with read_file \
         and verify the criterion against the actual file contents — do not \
         trust the report. If the list is empty, judge the criterion \
         against the situation. Respond with ONLY a JSON object, no prose, \
         no code fences:\n\
         {{\n  \
           \"matches\": <true if the work satisfies the criterion, otherwise false>,\n  \
           \"reason\": \"<1-2 sentences>\",\n  \
           \"discrepancies\": [\"<each file:line or file that does not satisfy the criterion>\"]\n\
         }}"
    );
    let value = run(client, config, context, &task).await?;
    serde_json::from_value(value).context("the work verdict does not match the required format")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn temp_paths_are_accepted() {
        assert!(is_within_temp("/tmp/automaton-analyst-test/fragment.rs"));
        assert!(is_within_temp("/tmp/../tmp/automaton-analyst-test"));
    }

    #[cfg(unix)]
    #[test]
    fn project_and_system_paths_are_refused() {
        assert!(!is_within_temp("/etc/passwd"));
        assert!(!is_within_temp("/tmp/../etc/passwd"));
        assert!(!is_within_temp("relative-file.txt")); // resolves into the project
    }

    #[test]
    fn proposal_parses_with_defaults() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"tactic": "fix_bug", "parameters": {"repo_root": "."}, "justification": "fits"}"#,
        )
        .unwrap();
        let proposal: Proposal = serde_json::from_value(value).unwrap();
        assert_eq!(proposal.tactic, "fix_bug");
        assert_eq!(proposal.parameters.get("repo_root").map(String::as_str), Some("."));
    }

    #[test]
    fn proposal_requires_tactic_field() {
        let value: serde_json::Value = serde_json::from_str(r#"{"parameters": {}}"#).unwrap();
        assert!(serde_json::from_value::<Proposal>(value).is_err());
    }

    #[test]
    fn report_verdict_parses() {
        let value: serde_json::Value =
            serde_json::from_str(r#"{"matches": false, "reason": "no fix", "discrepancies": ["claims tests pass"]}"#).unwrap();
        let verdict: ReportVerdict = serde_json::from_value(value).unwrap();
        assert!(!verdict.matches);
        assert_eq!(verdict.discrepancies.len(), 1);
    }

    #[test]
    fn analyst_tools_are_read_and_temp_write_only() {
        let names: Vec<_> = analyst_tools()
            .iter()
            .map(|def| def.function.name.clone())
            .collect();
        assert_eq!(names, ["read_file", "write_file"]);
    }
}
