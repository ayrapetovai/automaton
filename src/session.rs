use crate::llm::types::Message;

/// Minimal system prompt for stage 2; expanded in later stages (FSM and
/// tactic context).
const SYSTEM_PROMPT: &str = "\
You are automaton, a text-interface harness that helps write code with an LLM.
You have tools to read files, write files, and run shell commands; commands
are checked for safety before they run. Be concise and precise, make minimal
targeted changes, and describe your actions step by step.";

/// Dialogue history of one session (in memory for now; the session journal
/// arrives in stage 3).
pub struct Session {
    messages: Vec<Message>,
}

impl Session {
    pub fn new() -> Self {
        Self {
            messages: vec![Message::System {
                content: SYSTEM_PROMPT.to_string(),
            }],
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }
}