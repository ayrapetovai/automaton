use anyhow::{Result, bail};

use crate::tactic::{self, State, Tactic};

/// Result of applying a transition.
#[derive(Debug)]
pub struct AppliedTransition {
    pub from: String,
    pub to: String,
}

/// The finite state machine of an active tactic (DESIGN.md §3): the LLM
/// walks the workflow by calling `state_done`; gates gate transitions and
/// are evaluated from stage 4.
pub struct Fsm {
    tactic: Tactic,
    current: String,
}

impl Fsm {
    pub fn new(tactic: Tactic) -> Result<Self> {
        Ok(Self {
            current: tactic.tactic.entry.clone(),
            tactic,
        })
    }

    pub fn tactic(&self) -> &Tactic {
        &self.tactic
    }

    #[allow(dead_code)] // consumed from stage 4 (gate execution) and tests
    pub fn current(&self) -> &str {
        &self.current
    }

    /// The current declared state; `None` for the built-in terminals.
    pub fn current_state(&self) -> Option<&State> {
        self.tactic
            .state
            .iter()
            .find(|state| state.id == self.current)
    }

    pub fn is_terminal(&self) -> bool {
        self.current.eq_ignore_ascii_case(tactic::DONE)
            || self.current.eq_ignore_ascii_case(tactic::ABORTED)
            || self.current_state().is_some_and(State::is_terminal)
    }

    /// Applies the transition triggered by `state_done(state_id)`: `state_id`
    /// must be the current state, and the current state must have exactly one
    /// outgoing transition (several transitions need gate-based selection,
    /// stage 4).
    pub fn state_done(&mut self, state_id: &str) -> Result<AppliedTransition> {
        if state_id != self.current {
            bail!(
                "state `{state_id}` is not the current state (`{}`)",
                self.current
            );
        }
        if self.is_terminal() {
            bail!("already in the terminal state `{}`", self.current);
        }
        let outgoing: Vec<_> = self
            .tactic
            .transition
            .iter()
            .filter(|transition| transition.from == self.current)
            .collect();
        match outgoing.len() {
            0 => bail!("state `{}` has no outgoing transitions", self.current),
            1 => {}
            count => bail!(
                "state `{}` has {count} outgoing transitions; \
                 gate-based selection arrives in stage 4",
                self.current
            ),
        }
        let applied = AppliedTransition {
            from: self.current.clone(),
            to: outgoing[0].to.clone(),
        };
        self.current = applied.to.clone();
        Ok(applied)
    }

    /// Aborts the workflow: moves to the built-in ABORTED terminal.
    pub fn abort(&mut self) -> Result<()> {
        if self.is_terminal() {
            bail!("already in the terminal state `{}`", self.current);
        }
        self.current = tactic::ABORTED.to_string();
        Ok(())
    }

    /// The tactic context block for the system prompt.
    pub fn prompt_context(&self) -> String {
        let header = &self.tactic.tactic;
        let mut context = format!(
            "You are working within the tactic \"{}\" ({}). {}\n",
            header.title, header.id, header.description
        );
        if self.is_terminal() {
            context.push_str(&format!(
                "The workflow reached the terminal state `{}`. \
                 No further transitions are possible.",
                self.current
            ));
            return context;
        }
        if let Some(state) = self.current_state() {
            context.push_str(&format!(
                "Current state: {} — {}\nGoal: {}\n",
                state.id, state.title, state.goal
            ));
        }
        let outgoing: Vec<_> = self
            .tactic
            .transition
            .iter()
            .filter(|transition| transition.from == self.current)
            .collect();
        if outgoing.len() == 1 {
            context.push_str(&format!(
                "When the work in this state is complete, call the state_done \
                 tool with state_id \"{}\" and a report of what was done. \
                 The transition leads to `{}`.",
                self.current, outgoing[0].to
            ));
        }
        context
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tactic::FIX_BUG;

    fn fixture() -> Fsm {
        Fsm::new(tactic::parse(FIX_BUG).unwrap()).unwrap()
    }

    fn step(fsm: &mut Fsm) {
        let id = fsm.current().to_string();
        fsm.state_done(&id).unwrap();
    }

    #[test]
    fn starts_at_entry() {
        let fsm = fixture();
        assert_eq!(fsm.current(), "reproduce");
        assert!(!fsm.is_terminal());
        assert_eq!(fsm.current_state().map(|s| s.id.as_str()), Some("reproduce"));
    }

    #[test]
    fn state_done_walks_the_workflow() {
        let mut fsm = fixture();
        let applied = {
            let id = fsm.current().to_string();
            fsm.state_done(&id).unwrap()
        };
        assert_eq!(applied.from, "reproduce");
        assert_eq!(applied.to, "report");
        for _ in 0..3 {
            step(&mut fsm); // report → fix → verify → done
        }
        assert_eq!(fsm.current(), "done");
        assert!(fsm.is_terminal());
        assert!(fsm.current_state().is_none());
    }

    #[test]
    fn wrong_state_is_rejected() {
        let mut fsm = fixture();
        let error = fsm.state_done("fix").unwrap_err();
        assert!(error.to_string().contains("not the current state"));
        assert_eq!(fsm.current(), "reproduce");
    }

    #[test]
    fn terminal_state_rejects_state_done() {
        let mut fsm = fixture();
        for _ in 0..4 {
            step(&mut fsm);
        }
        let error = fsm.state_done("done").unwrap_err();
        assert!(error.to_string().contains("terminal"));
    }

    #[test]
    fn ambiguous_transition_is_rejected_until_stage_4() {
        let text = FIX_BUG.replace(
            "[[transition]]\nfrom = \"report\"\nto   = \"fix\"",
            "[[transition]]\nfrom = \"report\"\nto   = \"fix\"\n\n\
             [[transition]]\nfrom = \"report\"\nto   = \"verify\"",
        );
        let mut fsm = Fsm::new(tactic::parse(&text).unwrap()).unwrap();
        step(&mut fsm); // reproduce → report
        let error = fsm.state_done("report").unwrap_err();
        assert!(error.to_string().contains("2 outgoing transitions"));
    }

    #[test]
    fn abort_moves_to_builtin_terminal() {
        let mut fsm = fixture();
        fsm.abort().unwrap();
        assert_eq!(fsm.current(), tactic::ABORTED);
        assert!(fsm.is_terminal());
        assert!(fsm.abort().is_err());
        assert!(fsm.state_done("reproduce").is_err());
    }

    #[test]
    fn custom_terminal_state_is_terminal() {
        let text = r#"
[tactic]
id    = "minimal"
title = "Minimal"
entry = "start"

[[state]]
id    = "start"
title = "Start"
kind  = "task"
goal  = "Do it."

[[state]]
id    = "finish"
title = "Finish"
kind  = "terminal"

[[transition]]
from = "start"
to   = "finish"
"#;
        let mut fsm = Fsm::new(tactic::parse(text).unwrap()).unwrap();
        assert!(!fsm.is_terminal());
        step(&mut fsm);
        assert!(fsm.is_terminal());
        assert!(fsm.state_done("finish").is_err());
    }

    #[test]
    fn prompt_context_mentions_current_state() {
        let mut fsm = fixture();
        let context = fsm.prompt_context();
        assert!(context.contains("Fix a bug"));
        assert!(context.contains("Current state: reproduce"));
        assert!(context.contains("state_done"));
        step(&mut fsm);
        let context = fsm.prompt_context();
        assert!(context.contains("Current state: report"));
    }
}