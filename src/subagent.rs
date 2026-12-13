use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::llm::client::Client;
use crate::llm::types::Message;

/// The command safety check task (MAIN.md: a subagent determines the safety
/// and meaningfulness of a command; GRILLING.md "Command check"). The
/// criteria are the ones adopted in PLAN.md decision 6.
const SAFETY_TASK: &str = "\
You are the command safety check subagent of automaton. The main LLM wants
to run a shell command in the user's project. Decide whether the command is
suspicious.

Treat the command as suspicious if it involves any of:
- network access (curl, wget, ssh, scp, git fetch/pull/push/clone, package
  index access);
- deletions or overwrites outside the project directory;
- package installations (pip install, npm install, cargo install, apt, ...);
- privilege escalation (sudo, doas, runas);
- writes to dotfiles, credentials, SSH keys, or shell configuration.

Also treat as suspicious any command you cannot clearly judge as safe.
Everything else is not suspicious.";

/// The mandatory answer format automaton can parse (GRILLING.md: subagents
/// return a format the harness parses; on mismatch — one reminder, then an
/// error).
const OUTPUT_FORMAT: &str = "\
Respond with ONLY a JSON object, no prose, no code fences:
{
  \"suspicious\": <true or false>,
  \"reason\": \"<why the command is suspicious, or why it is safe; 1-2 sentences>\",
  \"description\": \"<plain-language description of what the command does>\",
  \"subcommands\": [
    {\"command\": \"<part of the command>\", \"description\": \"<what this part does>\"}
  ]
}
\"subcommands\" must decompose the command into its parts (parts separated by
&&, ;, |, etc.); for a single simple command, one entry describing it.";

/// The reminder sent once when the subagent response did not match the
/// required format.
const NUDGE: &str = "\
Your previous response did not match the required format. Respond with ONLY
the JSON object described above: no prose, no code fences.";

/// The parsed verdict of the command safety check.
#[derive(Debug, Deserialize)]
pub struct SafetyVerdict {
    pub suspicious: bool,
    #[serde(default)]
    pub reason: String,
    pub description: String,
    #[serde(default)]
    pub subcommands: Vec<SubcommandDescription>,
}

/// One decomposed part of a command with its description.
#[derive(Debug, Deserialize)]
pub struct SubcommandDescription {
    pub command: String,
    pub description: String,
}

impl SafetyVerdict {
    pub fn from_value(value: serde_json::Value) -> Result<Self> {
        serde_json::from_value(value).context("safety verdict does not match the required format")
    }
}

/// Checks a command with the safety check subagent: a copy of the session
/// plus the task (DESIGN.md section 6: one mechanism for all subagents).
pub async fn check_command(
    client: &Client,
    model: &str,
    context: &[Message],
    command: &str,
) -> Result<SafetyVerdict> {
    let task = format!(
        "{SAFETY_TASK}\n\nCommand to check:\n```\n{command}\n```\n\n{OUTPUT_FORMAT}"
    );
    let value = ask_json(client, model, context, &task).await?;
    SafetyVerdict::from_value(value)
}

/// Asks a subagent for a JSON answer: the session copy (`context`) plus the
/// task, with a mandatory output format described inside `task`. On a format
/// mismatch — one reminder (NUDGE), then an error (GRILLING.md).
pub async fn ask_json(
    client: &Client,
    model: &str,
    context: &[Message],
    task: &str,
) -> Result<serde_json::Value> {
    let mut messages = context.to_vec();
    messages.push(Message::User {
        content: task.to_string(),
    });

    let reply = client.chat(model, &messages).await?;
    let text = assistant_content(&reply).unwrap_or_default();
    if let Ok(value) = extract_json(&text) {
        return Ok(value);
    }

    // One reminder, then an error.
    messages.push(Message::Assistant {
        content: Some(text.to_string()),
        tool_calls: None,
    });
    messages.push(Message::User {
        content: NUDGE.to_string(),
    });
    let reply = client.chat(model, &messages).await?;
    let text = assistant_content(&reply).unwrap_or_default();
    extract_json(&text).context("subagent response did not match the required format after a reminder")
}

fn assistant_content(message: &Message) -> Option<&str> {
    match message {
        Message::Assistant { content, .. } => content.as_deref(),
        _ => None,
    }
}

/// Parses a JSON object out of a model response: bare JSON first, then the
/// outermost `{...}` span (tolerating code fences and surrounding prose).
pub fn extract_json(text: &str) -> Result<serde_json::Value> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok(value);
    }
    let start = trimmed
        .find('{')
        .context("no JSON object in the response")?;
    let end = trimmed
        .rfind('}')
        .context("no JSON object in the response")?;
    if end <= start {
        bail!("no JSON object in the response");
    }
    serde_json::from_str(&trimmed[start..=end]).context("the response is not valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_json_bare() {
        let value = extract_json(r#"{"suspicious": false}"#).unwrap();
        assert_eq!(value["suspicious"], false);
    }

    #[test]
    fn extract_json_fenced() {
        let value = extract_json("```json\n{\"suspicious\": true}\n```").unwrap();
        assert_eq!(value["suspicious"], true);
    }

    #[test]
    fn extract_json_with_prose() {
        let value =
            extract_json("Here is my verdict: {\"suspicious\": true, \"reason\": \"x\"} done.")
                .unwrap();
        assert_eq!(value["reason"], "x");
    }

    #[test]
    fn extract_json_without_object_fails() {
        assert!(extract_json("no json here").is_err());
        assert!(extract_json("").is_err());
    }

    #[test]
    fn verdict_parses_with_defaults() {
        let value: serde_json::Value =
            serde_json::from_str(r#"{"suspicious": true, "description": "d"}"#).unwrap();
        let verdict = SafetyVerdict::from_value(value).unwrap();
        assert!(verdict.suspicious);
        assert_eq!(verdict.description, "d");
        assert!(verdict.reason.is_empty());
        assert!(verdict.subcommands.is_empty());
    }

    #[test]
    fn verdict_requires_description() {
        let value: serde_json::Value = serde_json::from_str(r#"{"suspicious": false}"#).unwrap();
        assert!(SafetyVerdict::from_value(value).is_err());
    }
}