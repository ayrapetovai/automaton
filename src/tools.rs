use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::llm::types::{ToolDef, ToolFunction};

/// How much command/file output to keep (head + tail); beyond that it is
/// clipped. Concrete limits for gate outputs are a stage 4 decision
/// (PLAN.md decision 5); this is the tool-output analogue.
const OUTPUT_CLIP_BYTES: usize = 32 * 1024;

/// Command timeout; consistent with the command gate default (300 s,
/// TACTIC_FORMAT.md).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// The tools automaton provides to the LLM (MAIN.md: "the LLM uses
/// automaton's tools, on the same principle as in opencode").
pub fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            kind: "function",
            function: ToolFunction {
                name: "read_file",
                description: "Read a file and return its contents. Use it to inspect code before editing.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path, relative to the project root or absolute."
                        }
                    },
                    "required": ["path"]
                }),
            },
        },
        ToolDef {
            kind: "function",
            function: ToolFunction {
                name: "write_file",
                description: "Write content to a file, creating or overwriting it (parent directories are created). Prefer minimal, targeted changes.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path, relative to the project root or absolute."
                        },
                        "content": {
                            "type": "string",
                            "description": "The full new content of the file."
                        }
                    },
                    "required": ["path", "content"]
                }),
            },
        },
        ToolDef {
            kind: "function",
            function: ToolFunction {
                name: "run_command",
                description: "Run a shell command in the project root and return its output and exit code. The command is checked for safety before it runs.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The shell command to run."
                        }
                    },
                    "required": ["command"]
                }),
            },
        },
    ]
}

/// The `state_done` tool: the FSM transition trigger (TACTIC_FORMAT.md
/// section 1); offered only while a tactic is active.
pub fn state_done_def() -> ToolDef {
    ToolDef {
        kind: "function",
        function: ToolFunction {
            name: "state_done",
            description: "Declare the work in the current tactic state complete. \
                The report must state what was done, which files were changed, \
                and what confirms it.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "state_id": {
                        "type": "string",
                        "description": "The id of the current state."
                    },
                    "report": {
                        "type": "string",
                        "description": "Report of the work done in this state."
                    }
                },
                "required": ["state_id", "report"]
            }),
        },
    }
}

/// Extract a required string argument from tool-call arguments.
pub fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .with_context(|| format!("missing or non-string argument `{key}`"))
}

pub fn read_file(path: &str) -> Result<String> {
    let path = Path::new(path);
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(clip(&text, OUTPUT_CLIP_BYTES))
}

pub fn write_file(path: &str, content: &str) -> Result<String> {
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    std::fs::write(path, content)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(format!("wrote {} bytes to {}", content.len(), path.display()))
}

pub async fn run_command(command: &str) -> Result<String> {
    run_command_with_timeout(command, COMMAND_TIMEOUT).await
}

/// Runs a shell command, capturing its output; killed after `timeout`.
pub async fn run_command_with_timeout(command: &str, timeout: Duration) -> Result<String> {
    let (program, flag) = command_shell();
    let child = tokio::process::Command::new(program)
        .arg(flag)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn `{command}`"))?;

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(result) => result.with_context(|| format!("failed to run `{command}`"))?,
        Err(_) => {
            bail!(
                "command timed out after {}s and was killed",
                timeout.as_secs()
            );
        }
    };

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    let text = clip(&text, OUTPUT_CLIP_BYTES);
    let code = output.status.code().unwrap_or(-1);

    if text.is_empty() {
        Ok(format!("exit code: {code} (no output)"))
    } else {
        Ok(format!("exit code: {code}\n\n{text}"))
    }
}

#[cfg(windows)]
pub(crate) fn command_shell() -> (&'static str, &'static str) {
    ("cmd", "/C")
}

#[cfg(not(windows))]
pub(crate) fn command_shell() -> (&'static str, &'static str) {
    ("sh", "-c")
}

/// Keeps at most `max_bytes` of `text`, head + tail around a marker. The
/// cut points may fall inside a UTF-8 sequence; `from_utf8_lossy` replaces
/// the damaged bytes.
pub(crate) fn clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let half = max_bytes / 2;
    let head = String::from_utf8_lossy(&text.as_bytes()[..half]);
    let tail = String::from_utf8_lossy(&text.as_bytes()[text.len().saturating_sub(half)..]);
    format!(
        "{head}\n\n... [clipped: {} of {} bytes shown] ...\n\n{tail}",
        head.len() + tail.len(),
        text.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("automaton_test_{name}_{}", std::process::id()))
    }

    #[test]
    fn read_write_roundtrip() {
        let dir = temp_dir("roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested/file.txt");

        let message = write_file(path.to_str().unwrap(), "hello tools").unwrap();
        assert!(message.contains("wrote"), "unexpected message: {message}");

        let content = read_file(path.to_str().unwrap()).unwrap();
        assert_eq!(content, "hello tools");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_file_missing_reports_error() {
        let error = read_file("/nonexistent/automaton-test-file").unwrap_err();
        assert!(error.to_string().contains("failed to read"));
    }

    #[test]
    fn clip_keeps_small_text_intact() {
        assert_eq!(clip("hello", 100), "hello");
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let text = "a".repeat(1000);
        let clipped = clip(&text, 100);
        assert!(clipped.len() < 1000);
        assert!(clipped.starts_with("aaa"));
        assert!(clipped.ends_with("aaa"));
        assert!(clipped.contains("clipped"));
        // The shown content is bounded by max_bytes (head + tail together),
        // not doubled: the marker reports exactly 100 of 1000 bytes shown.
        assert!(clipped.contains("100 of 1000 bytes shown"));
    }

    #[test]
    fn clip_respects_char_boundaries() {
        let text = "ю".repeat(100); // multi-byte UTF-8
        let clipped = clip(&text, 33);
        assert!(clipped.contains("clipped"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_returns_output_and_exit_code() {
        let out = run_command_with_timeout("echo hello", Duration::from_secs(10))
            .await
            .unwrap();
        assert!(out.contains("hello"));
        assert!(out.contains("exit code: 0"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_reports_nonzero_exit() {
        let out = run_command_with_timeout("echo oops >&2; exit 3", Duration::from_secs(10))
            .await
            .unwrap();
        assert!(out.contains("exit code: 3"));
        assert!(out.contains("oops"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_timeout_kills() {
        let result = run_command_with_timeout("sleep 30", Duration::from_secs(1)).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }
}