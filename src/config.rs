use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Deserialize;

/// A text-interface harness for managing LLM-driven code writing.
///
/// The LLM connection settings may also live in the config file
/// `<config>/automaton/config.toml` (e.g. `~/.config/automaton/config.toml`
/// on Linux). Priority: CLI arguments > environment variables > config file
/// > built-in defaults.
#[derive(Debug, Parser)]
#[command(name = "automaton", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// OpenAI-compatible API base URL.
    ///
    /// Resolved: flag > `AUTOMATON_BASE_URL` > `llm.base_url` in the config
    /// file > the built-in default.
    #[arg(long, env = "AUTOMATON_BASE_URL")]
    pub base_url: Option<String>,

    /// Model name.
    ///
    /// Resolved: flag > `AUTOMATON_MODEL` > `llm.model` in the config file >
    /// `gpt-4o`.
    #[arg(long, env = "AUTOMATON_MODEL")]
    pub model: Option<String>,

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

/// The optional config file `<config>/automaton/config.toml` — the
/// lowest-priority layer: CLI arguments, then environment variables, then
/// this file, then the built-in defaults. The location comes from the `dirs`
/// crate: the `XDG_CONFIG_HOME` environment variable on Linux (fallback
/// `~/.config`), elsewhere the platform config dir — the same directory as
/// the user tactics and the user-level `mcp.toml`.
#[derive(Debug, Deserialize)]
pub struct ConfigFile {
    #[serde(default)]
    pub llm: LlmConfig,
}

/// The `[llm]` section: the LLM connection defaults.
#[derive(Debug, Default, Deserialize)]
pub struct LlmConfig {
    pub base_url: Option<String>,
    pub model: Option<String>,
    /// The NAME of the env var the API key is read from (not the key
    /// itself). Resolution: `AUTOMATON_API_KEY` > this variable >
    /// `OPENAI_API_KEY`.
    pub api_key_env: Option<String>,
}

impl ConfigFile {
    /// Reject empty values: an empty base_url/model/api_key_env is a
    /// misconfiguration, not "unset".
    fn validate(&self, path: &std::path::Path) -> Result<()> {
        for (key, value) in [
            ("llm.base_url", self.llm.base_url.as_deref()),
            ("llm.model", self.llm.model.as_deref()),
            ("llm.api_key_env", self.llm.api_key_env.as_deref()),
        ] {
            if matches!(value, Some("")) {
                bail!("`{key}` is empty in {}", path.display());
            }
        }
        Ok(())
    }
}

/// Load the config file from the platform config directory
/// (`automaton_config_dir()`); a missing file or missing directory is
/// `Ok(None)`.
pub fn load_config_file() -> Result<Option<ConfigFile>> {
    let Some(dir) = automaton_config_dir() else {
        return Ok(None);
    };
    load_config_file_from(&dir.join("config.toml"))
}

/// Parse the config file at `path`. A missing file is `Ok(None)`; a
/// malformed file is a hard error (fail fast — the user wrote it on
/// purpose; silently ignoring it could send traffic to the wrong endpoint).
/// Unknown keys are ignored (forward compatibility).
pub fn load_config_file_from(path: &std::path::Path) -> Result<Option<ConfigFile>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let file: ConfigFile = toml::from_str(&text)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    file.validate(path)?;
    Ok(Some(file))
}

/// The built-in defaults (lowest priority of all).
const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_MODEL: &str = "gpt-4o";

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
        let file = load_config_file()?;
        let llm = file.as_ref().map(|f| &f.llm);
        let api_key = resolve_api_key(llm.and_then(|l| l.api_key_env.as_deref()))?;
        let (base_url, model) = resolve_llm(&cli, file.as_ref());
        let safety_model = cli
            .safety_model
            .clone()
            .unwrap_or_else(|| model.clone());
        let gate_model = cli.gate_model.clone().unwrap_or_else(|| model.clone());
        let summary_model = cli.summary_model.clone().unwrap_or_else(|| model.clone());
        let analyst_model = cli.analyst_model.clone().unwrap_or_else(|| model.clone());
        let inputs = parse_inputs(&cli.input)?;
        Ok(Self {
            base_url,
            model,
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

/// The LLM connection resolution, pure for testability: CLI flag (with the
/// env var already applied by clap) > config file > built-in default.
fn resolve_llm(cli: &Cli, file: Option<&ConfigFile>) -> (String, String) {
    let llm = file.map(|f| &f.llm);
    let base_url = cli
        .base_url
        .clone()
        .or_else(|| llm.and_then(|l| l.base_url.clone()))
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let model = cli
        .model
        .clone()
        .or_else(|| llm.and_then(|l| l.model.clone()))
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    (base_url, model)
}

/// The API key chain: `AUTOMATON_API_KEY` > the env var named by
/// `api_key_env` in the config file > `OPENAI_API_KEY`. A named variable
/// that is not set is a hard error naming the variable — falling through
/// to `OPENAI_API_KEY` could silently send the wrong key to the wrong
/// endpoint.
fn resolve_api_key(configured_var: Option<&str>) -> Result<String> {
    pick_api_key(
        std::env::var("AUTOMATON_API_KEY").ok(),
        std::env::var("OPENAI_API_KEY").ok(),
        configured_var.map(|name| (name, std::env::var(name).ok())),
    )
}

/// The pure core of the API key chain (see `resolve_api_key`).
fn pick_api_key(
    automaton_key: Option<String>,
    openai_key: Option<String>,
    named: Option<(&str, Option<String>)>,
) -> Result<String> {
    if let Some(key) = automaton_key {
        return Ok(key);
    }
    if let Some((name, value)) = named {
        return value.ok_or_else(|| {
            anyhow::anyhow!("`api_key_env = \"{name}\"` in the config file names an env var that is not set")
        });
    }
    openai_key.ok_or_else(|| {
        anyhow::anyhow!(
            "no API key set: export AUTOMATON_API_KEY, or set `api_key_env` in \
             <config>/automaton/config.toml and export that variable, or OPENAI_API_KEY"
        )
    })
}

/// The automaton config directory `<config>/automaton` (the `dirs` crate —
/// `XDG_CONFIG_HOME` or `~/.config` on Linux). Shared by the tactic catalog,
/// the MCP configuration, the config file, and `automaton install`.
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

    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    fn file_from(toml_text: &str) -> ConfigFile {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn defaults_are_applied() {
        let cli = cli(&["automaton"]);
        assert_eq!(cli.base_url, None);
        assert_eq!(cli.model, None);
        assert_eq!(cli.safety_model, None);
        assert_eq!(resolve_llm(&cli, None).0, DEFAULT_BASE_URL);
        assert_eq!(resolve_llm(&cli, None).1, DEFAULT_MODEL);
    }

    #[test]
    fn flags_override_defaults() {
        let cli = cli(&[
            "automaton",
            "--base-url",
            "http://localhost:8080/v1",
            "--model",
            "test-model",
            "--safety-model",
            "safety-model",
        ]);
        assert_eq!(cli.base_url.as_deref(), Some("http://localhost:8080/v1"));
        assert_eq!(cli.model.as_deref(), Some("test-model"));
        assert_eq!(cli.safety_model.as_deref(), Some("safety-model"));
        let (base_url, model) = resolve_llm(&cli, None);
        assert_eq!(base_url, "http://localhost:8080/v1");
        assert_eq!(model, "test-model");
    }

    #[test]
    fn input_flags_are_collected() {
        let cli = cli(&[
            "automaton",
            "--input",
            "repo_root=/tmp/repo",
            "--input",
            "url=http://x/y?a=b",
        ]);
        let inputs = parse_inputs(&cli.input).unwrap();
        assert_eq!(inputs.get("repo_root").map(String::as_str), Some("/tmp/repo"));
        // The value may contain `=`.
        assert_eq!(inputs.get("url").map(String::as_str), Some("http://x/y?a=b"));
    }

    #[test]
    fn malformed_input_is_rejected() {
        let entries = vec!["no-equals-here".to_string()];
        let err = parse_inputs(&entries).unwrap_err();
        assert!(err.to_string().contains("KEY=VALUE"), "unexpected: {err:#}");
    }

    #[test]
    fn no_markdown_flag_is_parsed() {
        let plain = cli(&["automaton"]);
        assert!(!plain.no_markdown);
        let flagged = cli(&["automaton", "--no-markdown"]);
        assert!(flagged.no_markdown);
    }

    // --- config file parsing -------------------------------------------

    #[test]
    fn missing_config_file_is_none() {
        let dir = std::env::temp_dir().join(format!("automaton-cfg-missing-{}", std::process::id()));
        let result = load_config_file_from(&dir.join("config.toml")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn config_file_parses_all_fields() {
        let file = file_from(
            r#"
            [llm]
            base_url = "http://localhost:8080/v1"
            model = "local-model"
            api_key_env = "MY_KEY"
            "#,
        );
        assert_eq!(file.llm.base_url.as_deref(), Some("http://localhost:8080/v1"));
        assert_eq!(file.llm.model.as_deref(), Some("local-model"));
        assert_eq!(file.llm.api_key_env.as_deref(), Some("MY_KEY"));
        file.validate(std::path::Path::new("config.toml")).unwrap();
    }

    #[test]
    fn config_file_fields_are_optional() {
        let file = file_from("[llm]\nmodel = \"only-model\"\n");
        assert_eq!(file.llm.model.as_deref(), Some("only-model"));
        assert_eq!(file.llm.base_url, None);
        assert_eq!(file.llm.api_key_env, None);

        let empty = file_from("");
        assert_eq!(empty.llm.base_url, None);
        assert_eq!(empty.llm.model, None);
        assert_eq!(empty.llm.api_key_env, None);
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let file = file_from(
            r#"
            future_setting = 42

            [llm]
            model = "m"
            unknown = true
            "#,
        );
        assert_eq!(file.llm.model.as_deref(), Some("m"));
    }

    #[test]
    fn malformed_config_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("automaton-cfg-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "this is not [ valid toml").unwrap();
        let err = load_config_file_from(&path).unwrap_err();
        assert!(err.to_string().contains("failed to parse"), "unexpected: {err:#}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_config_values_are_rejected() {
        let file = file_from("[llm]\nbase_url = \"\"\n");
        let err = file.validate(std::path::Path::new("config.toml")).unwrap_err();
        assert!(err.to_string().contains("llm.base_url"), "unexpected: {err:#}");

        let file = file_from("[llm]\napi_key_env = \"\"\n");
        let err = file.validate(std::path::Path::new("config.toml")).unwrap_err();
        assert!(err.to_string().contains("llm.api_key_env"), "unexpected: {err:#}");
    }

    // --- resolution priority --------------------------------------------

    #[test]
    fn config_file_fills_unset_flags() {
        let cli = cli(&["automaton"]);
        let file = file_from("[llm]\nbase_url = \"http://from-file/v1\"\nmodel = \"file-model\"\n");
        let (base_url, model) = resolve_llm(&cli, Some(&file));
        assert_eq!(base_url, "http://from-file/v1");
        assert_eq!(model, "file-model");
    }

    #[test]
    fn flags_win_over_config_file() {
        let cli = cli(&["automaton", "--base-url", "http://from-cli/v1", "--model", "cli-model"]);
        let file = file_from("[llm]\nbase_url = \"http://from-file/v1\"\nmodel = \"file-model\"\n");
        let (base_url, model) = resolve_llm(&cli, Some(&file));
        assert_eq!(base_url, "http://from-cli/v1");
        assert_eq!(model, "cli-model");
    }

    // --- API key chain ----------------------------------------------------

    #[test]
    fn api_key_automaton_var_wins() {
        let key = pick_api_key(
            Some("automaton".to_string()),
            Some("openai".to_string()),
            Some(("NAMED", Some("named".to_string()))),
        )
        .unwrap();
        assert_eq!(key, "automaton");
    }

    #[test]
    fn api_key_named_var_wins_over_openai() {
        let key = pick_api_key(
            None,
            Some("openai".to_string()),
            Some(("NAMED", Some("named".to_string()))),
        )
        .unwrap();
        assert_eq!(key, "named");
    }

    #[test]
    fn api_key_named_var_unset_is_an_error() {
        let err = pick_api_key(None, Some("openai".to_string()), Some(("NAMED", None))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("NAMED"), "the error must name the variable: {msg}");
        assert!(msg.contains("api_key_env"), "unexpected: {msg}");
    }

    #[test]
    fn api_key_falls_back_to_openai() {
        let key = pick_api_key(None, Some("openai".to_string()), None).unwrap();
        assert_eq!(key, "openai");
    }

    #[test]
    fn api_key_missing_everywhere_is_an_error() {
        let err = pick_api_key(None, None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("AUTOMATON_API_KEY"), "unexpected: {msg}");
        assert!(msg.contains("api_key_env"), "unexpected: {msg}");
        assert!(msg.contains("OPENAI_API_KEY"), "unexpected: {msg}");
    }
}