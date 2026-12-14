//! Session compaction — the lazy port of the opencode algorithm (GRILLING.md
//! step 2, DESIGN.md §5). Triggers in the MVP (PLAN.md decision 4: lazy
//! only): manual (`/compact`), on a gate request (before an llm gate), and
//! the auto ceiling before a main request. Background precompute is deferred.

use anyhow::{Result, bail};

use crate::journal::{Event, Journal};
use crate::llm::client::Client;
use crate::llm::types::Message;
use crate::session::Session;

/// Keep tail: the most recent messages stay verbatim next to the summary
/// (GRILLING step 2.2, default ~15k tokens).
const KEEP_TAIL_TOKENS: usize = 15_000;

/// The llm-gate checkpoint tail limit (PLAN.md decision 5: ≈15k tokens;
/// token estimate is chars/4, so 60k chars).
const GATE_TAIL_CHARS: usize = KEEP_TAIL_TOKENS * 4;

/// The checkpoint marker (GRILLING step 2.5).
const CHECKPOINT_MARK: &str = "<conversation-checkpoint>";

/// Rough token estimate without a tokenizer: ~4 chars per token. Good enough
/// for threshold decisions; never used for correctness.
fn estimate_tokens(text: &str) -> usize {
    text.len() / 4
}

/// Token estimate of one message.
fn message_tokens(message: &Message) -> usize {
    match message {
        Message::System { content } | Message::User { content } => estimate_tokens(content) + 4,
        Message::Assistant { content, tool_calls } => {
            let text = content.as_deref().map(estimate_tokens).unwrap_or(0);
            let calls = tool_calls.as_ref().map_or(0, |calls| {
                calls
                    .iter()
                    .map(|call| {
                        estimate_tokens(&call.function.name)
                            + estimate_tokens(&call.function.arguments)
                    })
                    .sum::<usize>()
            });
            text + calls + 4
        }
        Message::Tool { content, .. } => estimate_tokens(content) + 4,
    }
}

/// Token estimate of a message history.
fn estimate_history_tokens(messages: &[Message]) -> usize {
    messages.iter().map(message_tokens).sum()
}

/// The compaction ceiling: model window − buffer (15% of the window, but at
/// least 16k tokens of reserve; GRILLING step 2.1).
fn ceiling(context_window: usize) -> usize {
    let buffer = (context_window / 100 * 15).max(16_384).min(context_window);
    context_window.saturating_sub(buffer)
}

/// Whether the history strictly exceeds the ceiling (the auto trigger).
fn should_compact(messages: &[Message], context_window: usize) -> bool {
    estimate_history_tokens(messages) > ceiling(context_window)
}

/// The summarization instruction (GRILLING step 2.3–2.4): the whole history
/// is sent as-is with the instruction appended (prompt-cache friendly); the
/// model must produce the fixed template.
const SUMMARIZE_TASK: &str = "\
Summarize the conversation so far into a single checkpoint. Reply with ONLY
the Markdown checkpoint, no prose before or after. The checkpoint MUST use
these sections (omit a section only if genuinely inapplicable):

## Objective
1-2 sentences on what the user is trying to accomplish.
## Requirements
Constraints, preferences, scope boundaries.
## Decisions
Decisions already made and why.
## Work State
### Completed
### Active
### Blocked
## Next Move
Ordered list of next actions.
## Relevant Files
At most 15 files/directories needed to continue, with a reason for each.
## Important Context
Facts without which one cannot continue and cannot easily find on one's own.

Rules: concise single-line bullets; do not restate what the next agent can
recover from the code; preserve exactly file paths, symbol names, commands,
error strings, URLs, identifiers; carry forward only unanswered user
questions verbatim; preserve workflow state (uncommitted/committed/pushed);
do not mention that the context was compacted; do not continue the task and
do not call tools.";

/// Update mode instruction (GRILLING step 2.5): an existing checkpoint is
/// consolidated, newer takes precedence over older.
const UPDATE_TASK: &str = "\
The conversation already contains a previous checkpoint. UPDATE the existing
checkpoint into one consolidated summary following the same template
(## Objective / ## Requirements / ## Decisions / ## Work State / ## Next
Move / ## Relevant Files / ## Important Context). Newer information takes
precedence over older: move completed work out of Active, remove resolved
questions, overwrite contradicting old material. Reply with ONLY the
Markdown checkpoint.";

/// The reminder sent once when the summary did not follow the template.
const NUDGE: &str = "\
Your previous response did not follow the required checkpoint template. \
Reply with ONLY the Markdown checkpoint with the required sections.";

/// Runs a compaction: summarizes the history (or updates the existing
/// checkpoint) and replaces the session messages with
/// `[system, <checkpoint>]`. Returns the estimated tokens before/after.
///
/// The summarization request carries the whole history as-is plus the
/// instruction (prompt-cache friendly); on a template mismatch — one NUDGE,
/// then an error and the history is left untouched.
pub async fn compact(
    client: &Client,
    model: &str,
    session: &mut Session,
    journal: &Journal,
) -> Result<(u64, u64)> {
    let before = estimate_history_tokens(session.messages()) as u64;

    let history = session.messages().to_vec();
    let update_mode = history
        .iter()
        .any(|message| content_of(message).is_some_and(|c| c.contains(CHECKPOINT_MARK)));
    let instruction = if update_mode { UPDATE_TASK } else { SUMMARIZE_TASK };

    // The whole history as-is + the instruction at the end.
    let mut request = history.clone();
    request.push(Message::User {
        content: instruction.to_string(),
    });

    let mut reply = client.chat(model, &request).await?;
    let mut summary = content_of(&reply).unwrap_or_default().to_string();
    if !follows_template(&summary) {
        // One NUDGE, then an error.
        request.push(reply);
        request.push(Message::User {
            content: NUDGE.to_string(),
        });
        reply = client.chat(model, &request).await?;
        summary = content_of(&reply).unwrap_or_default().to_string();
        if !follows_template(&summary) {
            bail!("the summary did not follow the checkpoint template after a reminder");
        }
    }

    // The checkpoint replaces the whole history (system stays first); the
    // keep tail travels inside it as text (GRILLING step 2.2, 2.5).
    let tail = split_tail(&history);
    let transcript = render_transcript(&tail);
    let checkpoint = format!(
        "{CHECKPOINT_MARK}\n<summary>\n{}\n</summary>\n<recent-context>\n{transcript}\n</{CHECKPOINT_MARK}>",
        summary.trim()
    );

    let mut messages: Vec<Message> = Vec::with_capacity(2);
    if let Some(system) = history.first().filter(|m| matches!(m, Message::System { .. })) {
        messages.push(system.clone());
    }
    messages.push(Message::User { content: checkpoint });
    let after = estimate_history_tokens(&messages) as u64;

    session.replace(messages);
    journal.record(&Event::Compacted { before, after });
    println!("[compacted] context {before} → {after} tokens (estimated)");
    Ok((before, after))
}

/// Whether the summary looks like the required template: at least the
/// Objective and Work State sections.
fn follows_template(summary: &str) -> bool {
    summary.contains("## Objective") && summary.contains("## Work State")
}

/// The index where the keep tail starts: walk from the end until the tail
/// reaches `KEEP_TAIL_TOKENS`. The boundary is moved past any dangling tool
/// results so a tool result never loses its assistant call.
fn split_tail(messages: &[Message]) -> &[Message] {
    let mut tokens = 0;
    let mut split = messages.len();
    for message in messages.iter().rev() {
        let size = message_tokens(message);
        if tokens + size > KEEP_TAIL_TOKENS && split < messages.len() {
            break;
        }
        tokens += size;
        split -= 1;
    }
    // Never split between an assistant tool call and its tool results.
    while split < messages.len() && matches!(messages[split], Message::Tool { .. }) {
        split += 1;
    }
    &messages[split..]
}

/// Renders messages as a plain-text transcript (the tail travels as text,
/// not as structured messages — GRILLING step 2.2).
fn render_transcript(messages: &[Message]) -> String {
    let mut transcript = String::new();
    for message in messages {
        match message {
            Message::System { content } => {
                transcript.push_str(&format!("[system] {content}\n"));
            }
            Message::User { content } => {
                transcript.push_str(&format!("[user] {content}\n"));
            }
            Message::Assistant { content, tool_calls } => {
                if let Some(content) = content {
                    transcript.push_str(&format!("[assistant] {content}\n"));
                }
                if let Some(calls) = tool_calls {
                    for call in calls {
                        transcript.push_str(&format!(
                            "[assistant tool call] {}({})\n",
                            call.function.name, call.function.arguments
                        ));
                    }
                }
            }
            Message::Tool { content, .. } => {
                transcript.push_str(&format!("[tool result] {content}\n"));
            }
        }
    }
    transcript
}

/// The checkpoint message of a history, if there is one.
fn checkpoint_text(messages: &[Message]) -> Option<&str> {
    messages.iter().find_map(|message| {
        content_of(message)
            .filter(|content| content.contains(CHECKPOINT_MARK))
    })
}

/// The context an llm gate subagent receives: the checkpoint if one exists,
/// otherwise the most recent history clipped to the gate tail limit (PLAN.md
/// decision 5).
pub fn gate_context(messages: &[Message]) -> String {
    if let Some(checkpoint) = checkpoint_text(messages) {
        return checkpoint.to_string();
    }
    let transcript = render_transcript(messages);
    if transcript.len() <= GATE_TAIL_CHARS {
        return transcript;
    }
    let tail = &transcript[transcript.len() - GATE_TAIL_CHARS..];
    format!("[transcript clipped to the last {} chars]\n{tail}", GATE_TAIL_CHARS)
}

fn content_of(message: &Message) -> Option<&str> {
    match message {
        Message::System { content } | Message::User { content } => Some(content),
        Message::Assistant { content, .. } => content.as_deref(),
        Message::Tool { content, .. } => Some(content),
    }
}

/// Whether a compaction is needed before the next request (the auto ceiling
/// trigger; also used as the lazy gate-request trigger); compacts and
/// journals when it is. Failures are reported but never fatal — the caller
/// continues with the full history.
pub async fn maybe_auto(
    client: &Client,
    model: &str,
    context_window: usize,
    session: &mut Session,
    journal: &Journal,
) {
    if !should_compact(session.messages(), context_window) {
        return;
    }
    if let Err(error) = compact(client, model, session, journal).await {
        eprintln!("compaction failed ({error:#}); continuing with the full history");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: impl Into<String>) -> Message {
        Message::User {
            content: text.into(),
        }
    }

    #[test]
    fn estimate_tokens_is_chars_over_four() {
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abc"), 0);
    }

    #[test]
    fn ceiling_reserves_at_least_16k() {
        // 128k window: buffer = max(15% = 19.2k, 16k) = 19.2k.
        assert_eq!(ceiling(128_000), 128_000 - 19_200);
        // Small window: the buffer is capped at the window itself.
        assert_eq!(ceiling(1_000), 0);
    }

    #[test]
    fn should_compact_triggers_over_the_ceiling() {
        let small = vec![user("hi")];
        assert!(!should_compact(&small, 128_000));
        let big = vec![user("x".repeat(500_000))]; // ≈125k tokens > 108.8k ceiling
        assert!(should_compact(&big, 128_000));
    }

    #[test]
    fn should_compact_boundary_is_strict() {
        // ceiling(128_000) = 108_800; a user message of 435_184 chars is
        // 108_796 + 4 = exactly 108_800 tokens — the ceiling itself. The
        // trigger is strict: only exceeding it compacts.
        let exact = vec![user(&"x".repeat(435_184))];
        assert_eq!(estimate_history_tokens(&exact), 108_800);
        assert!(!should_compact(&exact, 128_000));
        let over = vec![user(&"x".repeat(435_188))]; // one more token
        assert!(should_compact(&over, 128_000));
    }

    #[test]
    fn split_tail_keeps_the_recent_messages() {
        // 19k chars ≈ 4.75k tokens per message → the tail holds 3 messages
        // within the 15k-token budget.
        let messages: Vec<Message> = (0..10).map(|_| user(&"y".repeat(19_000))).collect();
        let tail = split_tail(&messages);
        assert_eq!(tail.len(), 3);
        assert!(estimate_tokens(&render_transcript(tail)) <= KEEP_TAIL_TOKENS);
    }

    #[test]
    fn split_tail_keeps_small_history_intact() {
        let messages = vec![user("a"), user("b")];
        assert_eq!(split_tail(&messages).len(), 2);
    }

    #[test]
    fn split_tail_does_not_orphan_tool_results() {
        let messages = vec![
            user("a"),
            Message::Assistant {
                content: None,
                tool_calls: Some(vec![crate::llm::types::ToolCall {
                    id: "1".to_string(),
                    kind: "function".to_string(),
                    function: crate::llm::types::FunctionCall {
                        name: "run_command".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
            },
            Message::Tool {
                tool_call_id: "1".to_string(),
                content: "ok".to_string(),
            },
        ];
        let tail = split_tail(&messages);
        assert!(!matches!(tail.first(), Some(Message::Tool { .. })));
    }

    #[test]
    fn split_tail_moves_past_a_tool_result_at_the_boundary() {
        // The budget is exhausted right before a tool result, so the split
        // boundary lands ON the tool result: the guard must move past it —
        // the tail never starts with an orphaned tool result. (The test
        // above never reaches the boundary; this one does.)
        let messages = vec![
            user(&"x".repeat(60_000)),
            Message::Tool {
                tool_call_id: "1".to_string(),
                content: "ok".to_string(),
            },
        ];
        let tail = split_tail(&messages);
        assert!(tail.is_empty());
        assert!(!matches!(tail.first(), Some(Message::Tool { .. })));
    }

    #[test]
    fn template_detection() {
        assert!(follows_template(
            "## Objective\nx\n## Work State\n### Completed\ny"
        ));
        assert!(!follows_template("here is a summary, I hope it helps"));
        assert!(!follows_template("## Objective only"));
    }

    #[test]
    fn checkpoint_is_found_in_history() {
        let messages = vec![
            user("hello"),
            user(format!("{CHECKPOINT_MARK}\n<summary>x</summary>\n<{CHECKPOINT_MARK}>")),
            user("next"),
        ];
        let found = checkpoint_text(&messages).unwrap();
        assert!(found.contains("<summary>x</summary>"));
    }

    #[test]
    fn gate_context_prefers_the_checkpoint() {
        let checkpoint = format!("{CHECKPOINT_MARK}\n<summary>s</summary>");
        let messages = vec![user("old"), user(checkpoint.clone()), user("new")];
        assert_eq!(gate_context(&messages), checkpoint);
    }

    #[test]
    fn gate_context_clips_a_long_transcript_to_the_tail() {
        let messages = vec![user("x".repeat(GATE_TAIL_CHARS * 2))];
        let context = gate_context(&messages);
        assert!(context.starts_with("[transcript clipped"));
        assert!(context.len() < GATE_TAIL_CHARS * 2);
    }

    #[test]
    fn render_transcript_labels_roles() {
        let messages = vec![user("do it")];
        assert_eq!(render_transcript(&messages), "[user] do it\n");
    }
}
