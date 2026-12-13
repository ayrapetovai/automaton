use crate::llm::types::Message;

/// Minimal system prompt for stage 1; expanded in later stages (FSM and
/// tactic context, tool descriptions).
const SYSTEM_PROMPT: &str = "\
You are automaton, a text-interface harness that helps write code with an LLM.
Be concise and precise. Describe your actions step by step.";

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