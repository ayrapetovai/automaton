use anyhow::{Context, Result};
use clap::Parser;

/// A text-interface harness for managing LLM-driven code writing.
#[derive(Debug, Parser)]
#[command(name = "automaton", version)]
pub struct Cli {
    /// OpenAI-compatible API base URL.
    #[arg(long, env = "AUTOMATON_BASE_URL", default_value = "https://api.openai.com/v1")]
    pub base_url: String,

    /// Model name.
    #[arg(long, env = "AUTOMATON_MODEL", default_value = "gpt-4o")]
    pub model: String,
}

impl Cli {
    /// API key: `AUTOMATON_API_KEY`, with `OPENAI_API_KEY` as fallback.
    pub fn api_key(&self) -> Result<String> {
        std::env::var("AUTOMATON_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .context("no API key set: export AUTOMATON_API_KEY or OPENAI_API_KEY")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_applied() {
        let cli = Cli::try_parse_from(["automaton"]).unwrap();
        assert_eq!(cli.base_url, "https://api.openai.com/v1");
        assert_eq!(cli.model, "gpt-4o");
    }

    #[test]
    fn flags_override_defaults() {
        let cli = Cli::try_parse_from([
            "automaton",
            "--base-url",
            "http://localhost:8080/v1",
            "--model",
            "test-model",
        ])
        .unwrap();
        assert_eq!(cli.base_url, "http://localhost:8080/v1");
        assert_eq!(cli.model, "test-model");
    }
}