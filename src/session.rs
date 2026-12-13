use crate::llm::types::Message;

/// The base system prompt; expanded in later stages (gates, workflow rules).
pub const BASE_PROMPT: &str = "\
You are automaton, a text-interface harness that helps write code with an LLM.
You have tools to read files, write files, and run shell commands; commands
are checked for safety before they run. Be concise and precise, make minimal
targeted changes, and describe your actions step by step.";

/// Dialogue history of one session (in memory for now; the session journal
/// covers the audit side, GRILLING.md 3.4).
pub struct Session {
    messages: Vec<Message>,
}

impl Session {
    pub fn new() -> Self {
        Self {
            messages: vec![Message::System {
                content: BASE_PROMPT.to_string(),
            }],
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Replaces the whole history (compaction: the checkpoint stands in for
    /// the old messages, GRILLING step 2.5).
    pub fn replace(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }

    /// Replaces the system prompt (the first message) — used to inject the
    /// active tactic context.
    pub fn update_system(&mut self, content: &str) {
        if let Some(Message::System {
            content: slot, ..
        }) = self.messages.first_mut()
        {
            *slot = content.to_string();
        }
    }
}