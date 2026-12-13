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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_with_the_base_prompt() {
        let session = Session::new();
        assert!(matches!(&session.messages()[0], Message::System { content } if content == BASE_PROMPT));
        assert_eq!(session.messages().len(), 1);
    }

    #[test]
    fn push_appends_messages() {
        let mut session = Session::new();
        session.push(Message::User {
            content: "hello".to_string(),
        });
        assert_eq!(session.messages().len(), 2);
        assert!(matches!(&session.messages()[1], Message::User { content } if content == "hello"));
    }

    #[test]
    fn replace_swaps_the_whole_history() {
        let mut session = Session::new();
        session.push(Message::User {
            content: "old".to_string(),
        });
        let checkpoint = vec![
            Message::System {
                content: "checkpoint".to_string(),
            },
            Message::User {
                content: "kept".to_string(),
            },
        ];
        session.replace(checkpoint);
        assert_eq!(session.messages().len(), 2);
        assert!(matches!(&session.messages()[0], Message::System { content } if content == "checkpoint"));
    }

    #[test]
    fn update_system_replaces_the_first_message_in_place() {
        let mut session = Session::new();
        session.push(Message::User {
            content: "hello".to_string(),
        });
        session.update_system("tactic context");
        // The user message survives; only the system slot changed.
        assert_eq!(session.messages().len(), 2);
        assert!(matches!(&session.messages()[0], Message::System { content } if content == "tactic context"));
        assert!(matches!(&session.messages()[1], Message::User { content } if content == "hello"));
    }

    #[test]
    fn update_system_on_an_empty_history_is_a_no_op() {
        let mut session = Session::new();
        // Simulate a history without a system message.
        session.replace(Vec::new());
        session.update_system("nothing to replace");
        assert!(session.messages().is_empty());
    }
}