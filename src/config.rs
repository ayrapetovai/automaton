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

    /// Model for the command safety check subagent (defaults to the main
    /// model; DESIGN.md section 6: models are configured per role).
    #[arg(long, env = "AUTOMATON_SAFETY_MODEL")]
    pub safety_model: Option<String>,

    /// Path to a tactic file (TOML) to activate at startup.
    #[arg(long)]
    pub tactic: Option<String>,
}

impl Cli {
    /// API key: `AUTOMATON_API_KEY`, with `OPENAI_API_KEY` as fallback.
    pub fn api_key(&self) -> Result<String> {
        std::env::var("AUTOMATON_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .context("no API key set: export AUTOMATON_API_KEY or OPENAI_API_KEY")
    }
}

/// Runtime configuration resolved from the CLI.
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub safety_model: String,
    pub tactic: Option<String>,
    pub api_key: String,
}

impl Config {
    pub fn from_cli(cli: Cli) -> Result<Self> {
        let api_key = cli.api_key()?;
        let safety_model = cli
            .safety_model
            .clone()
            .unwrap_or_else(|| cli.model.clone());
        Ok(Self {
            base_url: cli.base_url,
            model: cli.model,
            safety_model,
            tactic: cli.tactic,
            api_key,
        })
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
        assert_eq!(cli.safety_model, None);
    }

    #[test]
    fn flags_override_defaults() {
        let cli = Cli::try_parse_from([
            "automaton",
            "--base-url",
            "http://localhost:8080/v1",
            "--model",
            "test-model",
            "--safety-model",
            "safety-model",
        ])
        .unwrap();
        assert_eq!(cli.base_url, "http://localhost:8080/v1");
        assert_eq!(cli.model, "test-model");
        assert_eq!(cli.safety_model.as_deref(), Some("safety-model"));
    }
}