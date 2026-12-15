use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use anyhow::Result;
use serde::Serialize;

/// Append-only session journal: `.automaton/sessions/<session_id>/journal.jsonl`
/// in the project root (GRILLING.md 3.4). The journal is for debugging and
/// human audit, not a security barrier.
pub struct Journal {
    path: PathBuf,
}

/// One journal entry.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionStart { tactic: String, entry: String },
    /// The analyst proposed a tactic and the user confirmed it (GRILLING
    /// 4.2/4.4); parameters are the resolved tactic inputs.
    AnalystSelected {
        tactic: String,
        justification: String,
        parameters: Vec<(String, String)>,
    },
    StateEntered { state: String },
    Transition { from: String, to: String, report: String },
    ToolFile { operation: &'static str, path: String },
    /// A gate denied a transition (GRILLING 3.4: verdicts, routes, reasons,
    /// attempt numbers).
    GateDenied {
        from: String,
        to: String,
        gate: String,
        attempt: u32,
        route: &'static str,
        reason: String,
    },
    /// The user's decision at an ask_user escalation.
    UserDecision { gate: String, decision: &'static str },
    /// One MCP tool call by the main LLM (stage 6, GRILLING 6.5): the
    /// mandatory MCP gates cross-check the journal for successful calls.
    ToolMcp {
        server: String,
        tool: String,
        ok: bool,
        arguments: String,
    },
    /// A forced transition bypassing gates (only via a user command or an
    /// ask_user force-permit; GRILLING 3.3).
    Override { from: String, to: String },
    ModeChanged { mode: &'static str },
    /// Compaction ran; sizes are estimated tokens before/after.
    Compacted { before: u64, after: u64 },
    /// The session auto-paused (no_escalate limit exhausted).
    Paused { reason: String },
    SessionEnd { reason: &'static str },
}

impl Journal {
    /// Opens (creating the directory if needed) the journal of a session
    /// under `root`.
    pub fn open_at(root: &Path, session_id: &str) -> Result<Self> {
        let path = root
            .join(".automaton")
            .join("sessions")
            .join(session_id)
            .join("journal.jsonl");
        let parent = path
            .parent()
            .expect("the journal path always has a parent");
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create the journal directory {}", parent.display()))?;
        Ok(Self { path })
    }

    /// Opens the journal in the current directory (the project root).
    pub fn open(session_id: &str) -> Result<Self> {
        Self::open_at(Path::new("."), session_id)
    }

    /// Appends one entry. Journal failures are reported but never fatal:
    /// the journal is an audit aid, not a barrier.
    pub fn record(&self, event: &Event) {
        match serde_json::to_string(&Line {
            ts: now_secs(),
            event,
        }) {
            Ok(line) => {
                if let Err(error) = self.append(&line) {
                    eprintln!(
                        "journal: failed to write {}: {error:#}",
                        self.path.display()
                    );
                }
            }
            Err(error) => eprintln!("journal: failed to serialize an event: {error}"),
        }
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(file, "{line}")
    }

    /// Whether a **successful** MCP call to `server.tool` is recorded in the
    /// journal **in the current state** (the mandatory gate cross-check,
    /// GRILLING 6.5; TACTIC_FORMAT.md: "was the given MCP tool called in the
    /// current state"). A call counts only if it was recorded after the last
    /// `state_entered` event — entering a state resets the check; a failed
    /// call does not count.
    pub fn has_mcp_call_in_current_state(&self, server: &str, tool: &str) -> bool {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return false;
        };
        let mut called = false;
        for line in text.lines() {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            match event["type"].as_str() {
                // Entering any state (including a re-entry) resets the check:
                // the call must belong to the current state's work.
                Some("state_entered") => called = false,
                Some("tool_mcp")
                    if event["server"] == server
                        && event["tool"] == tool
                        && event["ok"] == true =>
                {
                    called = true;
                }
                _ => {}
            }
        }
        called
    }

    /// Paths of the files the LLM wrote in the current state — the work
    /// record for the `check` gate: `tool_file` "write" events recorded
    /// after the last `state_entered` (the same scoping as the MCP gate;
    /// entering a state resets the record). Reads do not count; the order
    /// of the first write is kept and duplicates collapse.
    pub fn current_state_writes(&self) -> Vec<String> {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut writes: Vec<String> = Vec::new();
        for line in text.lines() {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            match event["type"].as_str() {
                Some("state_entered") => writes.clear(),
                Some("tool_file") if event["operation"] == "write" => {
                    if let Some(path) = event["path"].as_str()
                        && !writes.iter().any(|kept| kept == path)
                    {
                        writes.push(path.to_string());
                    }
                }
                _ => {}
            }
        }
        writes
    }
}

#[derive(Serialize)]
struct Line<'a> {
    ts: u64,
    #[serde(flatten)]
    event: &'a Event,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// A fresh session id: epoch seconds + process id (no uuid dependency).
pub fn new_session_id() -> String {
    format!("{}-{}", now_secs(), std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_jsonl_events() {
        let dir =
            std::env::temp_dir().join(format!("automaton_journal_{}", std::process::id()));
        let journal = Journal::open_at(&dir, "test-session").unwrap();
        journal.record(&Event::SessionStart {
            tactic: "fix_bug".to_string(),
            entry: "reproduce".to_string(),
        });
        journal.record(&Event::StateEntered {
            state: "reproduce".to_string(),
        });
        journal.record(&Event::Transition {
            from: "reproduce".to_string(),
            to: "report".to_string(),
            report: "did it".to_string(),
        });
        journal.record(&Event::SessionEnd { reason: "quit" });

        let text = std::fs::read_to_string(
            dir.join(".automaton").join("sessions").join("test-session").join("journal.jsonl"),
        )
        .unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["type"], "session_start");
        assert_eq!(lines[0]["tactic"], "fix_bug");
        assert!(lines[0]["ts"].as_u64().unwrap() > 0);
        assert_eq!(lines[1]["type"], "state_entered");
        assert_eq!(lines[1]["state"], "reproduce");
        assert_eq!(lines[2]["type"], "transition");
        assert_eq!(lines[2]["report"], "did it");
        assert_eq!(lines[3]["type"], "session_end");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn records_are_appended() {
        let dir = std::env::temp_dir().join(format!(
            "automaton_journal_append_{}",
            std::process::id()
        ));
        let journal = Journal::open_at(&dir, "s").unwrap();
        journal.record(&Event::StateEntered { state: "a".to_string() });
        journal.record(&Event::StateEntered { state: "b".to_string() });
        let text = std::fs::read_to_string(
            dir.join(".automaton").join("sessions").join("s").join("journal.jsonl"),
        )
        .unwrap();
        assert_eq!(text.lines().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn current_state_writes_lists_writes_since_the_last_state_entered() {
        let dir = std::env::temp_dir().join(format!(
            "automaton_journal_writes_{}",
            std::process::id()
        ));
        let journal = Journal::open_at(&dir, "s").unwrap();

        // Nothing written yet: an empty work record.
        assert!(journal.current_state_writes().is_empty());

        journal.record(&Event::StateEntered {
            state: "comment".to_string(),
        });
        journal.record(&Event::ToolFile {
            operation: "write",
            path: "src/a.rs".to_string(),
        });
        journal.record(&Event::ToolFile {
            operation: "read",
            path: "src/b.rs".to_string(),
        });
        // A rewrite of an already-listed file collapses (first write order).
        journal.record(&Event::ToolFile {
            operation: "write",
            path: "src/a.rs".to_string(),
        });
        journal.record(&Event::ToolFile {
            operation: "write",
            path: "src/c.rs".to_string(),
        });
        assert_eq!(
            journal.current_state_writes(),
            vec!["src/a.rs".to_string(), "src/c.rs".to_string()]
        );

        // Entering a state resets the work record.
        journal.record(&Event::StateEntered {
            state: "done".to_string(),
        });
        assert!(journal.current_state_writes().is_empty());
        journal.record(&Event::ToolFile {
            operation: "write",
            path: "src/d.rs".to_string(),
        });
        assert_eq!(journal.current_state_writes(), vec!["src/d.rs".to_string()]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mcp_calls_count_only_when_successful_and_in_the_current_state() {
        let dir = std::env::temp_dir().join(format!(
            "automaton_journal_mcp_{}",
            std::process::id()
        ));
        let journal = Journal::open_at(&dir, "s").unwrap();
        assert!(!journal.has_mcp_call_in_current_state("semantic-memory", "code_search"));

        // Enter the state the gate checks.
        journal.record(&Event::StateEntered {
            state: "fix".to_string(),
        });

        journal.record(&Event::ToolMcp {
            server: "semantic-memory".to_string(),
            tool: "code_search".to_string(),
            ok: false,
            arguments: "{}".to_string(),
        });
        // A failed call does not count (GRILLING 6.5).
        assert!(!journal.has_mcp_call_in_current_state("semantic-memory", "code_search"));

        journal.record(&Event::ToolMcp {
            server: "semantic-memory".to_string(),
            tool: "code_search".to_string(),
            ok: true,
            arguments: "{\"query\": \"x\"}".to_string(),
        });
        assert!(journal.has_mcp_call_in_current_state("semantic-memory", "code_search"));
        // Other tools/servers do not match.
        assert!(!journal.has_mcp_call_in_current_state("semantic-memory", "other"));
        assert!(!journal.has_mcp_call_in_current_state("other-server", "code_search"));

        // Entering a new state resets the check: the call belonged to the
        // previous state's work (TACTIC_FORMAT.md: "in the current state").
        journal.record(&Event::StateEntered {
            state: "verify".to_string(),
        });
        assert!(!journal.has_mcp_call_in_current_state("semantic-memory", "code_search"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}