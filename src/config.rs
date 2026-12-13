use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

/// A text-interface harness for managing LLM-driven code writing.
#[derive(Debug, Parser)]
#[command(name = "automaton", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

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

    /// A tactic input value, `KEY=VALUE` (repeatable); referenced by gates
    /// as `{inputs.KEY}` (the analyst fills inputs automatically from
    /// stage 5).
    #[arg(long = "input", value_name = "KEY=VALUE")]
    pub input: Vec<String>,

    /// Model context window in tokens (compaction threshold).
    #[arg(long, env = "AUTOMATON_CONTEXT_WINDOW", default_value_t = 128_000)]
    pub context_window: usize,

    /// Model for the transition gate subagent (defaults to the main model;
    /// DESIGN.md section 6: models are configured per role).
    #[arg(long, env = "AUTOMATON_GATE_MODEL")]
    pub gate_model: Option<String>,

    /// Model for the summarization subagent (defaults to the main model;
    /// DESIGN.md section 6: models are configured per role).
    #[arg(long, env = "AUTOMATON_SUMMARY_MODEL")]
    pub summary_model: Option<String>,

    /// Model for the analyst subagent (defaults to the main model; DESIGN.md
    /// section 6: models are configured per role).
    #[arg(long, env = "AUTOMATON_ANALYST_MODEL")]
    pub analyst_model: Option<String>,

    /// Strategy directory (containing `strategy.toml`) that defines the
    /// tactic catalog for the analyst.
    #[arg(long, env = "AUTOMATON_STRATEGY")]
    pub strategy: Option<String>,

    /// Render the assistant's output as plain text (no streaming markdown
    /// renderer; GRILLING 7.4). Rendering is otherwise active only on a
    /// terminal without `NO_COLOR`.
    #[arg(long)]
    pub no_markdown: bool,
}

impl Cli {
    /// API key: `AUTOMATON_API_KEY`, with `OPENAI_API_KEY` as fallback.
    pub fn api_key(&self) -> Result<String> {
        std::env::var("AUTOMATON_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .context("no API key set: export AUTOMATON_API_KEY or OPENAI_API_KEY")
    }
}

/// The CLI subcommands (GRILLING 6.6).
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install a tactic (http(s) URL or local .toml path) into the user
    /// tactics directory; the catalog picks it up on the next run.
    Install {
        /// URL or local file path of the tactic.
        source: String,
    },
}

/// Runtime configuration resolved from the CLI.
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub safety_model: String,
    pub gate_model: String,
    pub summary_model: String,
    pub analyst_model: String,
    pub tactic: Option<String>,
    pub strategy: Option<String>,
    pub context_window: usize,
    /// Tactic input values from `--input KEY=VALUE`.
    pub inputs: std::collections::HashMap<String, String>,
    pub api_key: String,
    /// Plain-text output opt-out (GRILLING 7.4).
    pub no_markdown: bool,
}

impl Config {
    pub fn from_cli(cli: Cli) -> Result<Self> {
        let api_key = cli.api_key()?;
        let safety_model = cli
            .safety_model
            .clone()
            .unwrap_or_else(|| cli.model.clone());
        let gate_model = cli.gate_model.clone().unwrap_or_else(|| cli.model.clone());
        let summary_model = cli
            .summary_model
            .clone()
            .unwrap_or_else(|| cli.model.clone());
        let analyst_model = cli
            .analyst_model
            .clone()
            .unwrap_or_else(|| cli.model.clone());
        let inputs = parse_inputs(&cli.input)?;
        Ok(Self {
            base_url: cli.base_url,
            model: cli.model,
            safety_model,
            gate_model,
            summary_model,
            analyst_model,
            tactic: cli.tactic,
            strategy: cli.strategy,
            context_window: cli.context_window,
            inputs,
            api_key,
            no_markdown: cli.no_markdown,
        })
    }
}

/// The automaton config directory `<config>/automaton` (the `dirs` crate —
/// `XDG_CONFIG_HOME` or `~/.config` on Linux). Shared by the tactic catalog,
/// the MCP configuration, and `automaton install`.
pub fn automaton_config_dir() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|dir| dir.join("automaton"))
}

/// Parses the `--input KEY=VALUE` entries; the value may contain `=`.
fn parse_inputs(entries: &[String]) -> Result<std::collections::HashMap<String, String>> {
    let mut inputs = std::collections::HashMap::new();
    for entry in entries {
        let (key, value) = entry
            .split_once('=')
            .with_context(|| format!("--input expects KEY=VALUE, got `{entry}`"))?;
        inputs.insert(key.to_string(), value.to_string());
    }
    Ok(inputs)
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

    #[test]
    fn input_flags_are_collected() {
        let cli = Cli::try_parse_from([
            "automaton",
            "--input",
            "repo_root=/tmp/repo",
            "--input",
            "url=http://x/y?a=b",
        ])
        .unwrap();
        let inputs = parse_inputs(&cli.input).unwrap();
        assert_eq!(inputs.get("repo_root").map(String::as_str), Some("/tmp/repo"));
        // The value may contain `=`.
        assert_eq!(inputs.get("url").map(String::as_str), Some("http://x/y?a=b"));
    }

    #[test]
    fn malformed_input_is_rejected() {
        let entries = vec!["no-equals-here".to_string()];
        let error = parse_inputs(&entries).unwrap_err();
        assert!(error.to_string().contains("KEY=VALUE"), "unexpected: {error:#}");
    }

    #[test]
    fn no_markdown_flag_is_parsed() {
        let cli = Cli::try_parse_from(["automaton", "--no-markdown"]).unwrap();
        assert!(cli.no_markdown);
        let cli = Cli::try_parse_from(["automaton"]).unwrap();
        assert!(!cli.no_markdown);
    }
}