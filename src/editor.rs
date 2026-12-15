//! External editor integration: composing a message in `$EDITOR` (the
//! Ctrl+E binding and the `/edit` command). The editor command is
//! resolved from the environment — there is deliberately no fallback:
//! an unset `$EDITOR` is an error, not a silent `vi`.

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

/// The editor command from `$EDITOR` (it may contain arguments, e.g.
/// `code --wait`). Unset or empty is an error — the user must configure
/// it; no fallback default exists.
pub fn resolve_editor() -> Result<String> {
    match std::env::var("EDITOR") {
        Ok(command) if !command.trim().is_empty() => Ok(command),
        _ => bail!("no editor configured: set $EDITOR"),
    }
}

/// Parses the `/edit` command: `/edit` or `/edit <text>` yields the
/// prefill (trimmed); anything else — including `/editx`, which is a
/// different command as far as we care — yields `None`.
pub fn edit_command(input: &str) -> Option<String> {
    let rest = input.strip_prefix("/edit")?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim().to_string())
    } else {
        None
    }
}

/// Opens `prefill` in the editor command `cmd`, waits for it to exit,
/// and returns the file contents with one trailing newline stripped.
/// The temp file is always removed. A non-zero exit (or a spawn
/// failure) is an error — the caller keeps the original buffer.
pub async fn edit(cmd: &str, prefill: &str) -> Result<String> {
    edit_at(&buffer_file(), cmd, prefill).await
}

/// The path of a fresh buffer file (unique per call).
fn buffer_file() -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "automaton-edit-{}-{}.txt",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Writes `prefill` to `path`, opens it in `cmd`, waits, reads it back
/// (stripping one trailing newline) — and always removes `path`,
/// whatever happened in between.
async fn edit_at(path: &std::path::Path, cmd: &str, prefill: &str) -> Result<String> {
    std::fs::write(path, prefill)
        .with_context(|| format!("failed to write the editor buffer to {}", path.display()))?;
    let outcome = async {
        let status = spawn_editor(cmd, path).await?;
        if !status.success() {
            bail!("the editor exited with {status}");
        }
        std::fs::read(path).with_context(|| format!("failed to read back {}", path.display()))
    }
    .await;
    // The buffer file is never needed again — remove it.
    let _ = std::fs::remove_file(path);
    let bytes = outcome?;
    Ok(strip_one_newline(&String::from_utf8_lossy(&bytes)))
}

/// Strips exactly one trailing newline (editors always add one).
fn strip_one_newline(text: &str) -> String {
    text.strip_suffix('\n').unwrap_or(text).to_string()
}

/// Spawns the editor with the buffer file. A single-token command runs
/// directly (no shell); a command line with arguments goes through
/// `sh -c` / `cmd /C` so arguments work — the editor string is the
/// user's own, shell semantics are expected.
async fn spawn_editor(cmd: &str, path: &std::path::Path) -> Result<std::process::ExitStatus> {
    let mut command: tokio::process::Command = if cmd.split_whitespace().count() == 1 {
        let mut command = tokio::process::Command::new(cmd);
        command.arg(path);
        command
    } else {
        #[cfg(unix)]
        let command = {
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg(format!("{cmd} {}", shell_quote(path)));
            command
        };
        #[cfg(windows)]
        let command = {
            let mut command = tokio::process::Command::new("cmd");
            command.arg("/C").arg(format!("{cmd} {}", path.display()));
            command
        };
        command
    };
    // The editor owns the terminal: inherit stdin/stdout/stderr.
    command
        .status()
        .await
        .with_context(|| format!("failed to run the editor `{cmd}`"))
}

/// Single-quotes a path for `sh -c` (temp paths do not contain quotes,
/// but the escaping keeps it correct regardless).
#[cfg(unix)]
fn shell_quote(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_command_parses() {
        assert_eq!(edit_command("/edit"), Some(String::new()));
        assert_eq!(edit_command("/edit draft the readme"), Some("draft the readme".to_string()));
        assert_eq!(edit_command("/edit   spaced   "), Some("spaced".to_string()));
        // `/editx` is a different command — the boundary must hold.
        assert_eq!(edit_command("/editx"), None);
        assert_eq!(edit_command("/quit"), None);
        assert_eq!(edit_command("edit"), None);
    }

    #[test]
    fn resolve_editor_requires_the_variable() {
        // SAFETY (edition 2024): env mutation is process-global, but no
        // other test in this suite reads EDITOR, and the changes are
        // confined to this test process.
        unsafe {
            std::env::remove_var("EDITOR");
            let error = resolve_editor().unwrap_err();
            assert!(error.to_string().contains("$EDITOR"), "unexpected: {error}");

            std::env::set_var("EDITOR", "   ");
            let error = resolve_editor().unwrap_err();
            assert!(error.to_string().contains("$EDITOR"), "unexpected: {error}");

            std::env::set_var("EDITOR", "code --wait");
            assert_eq!(resolve_editor().unwrap(), "code --wait");
            std::env::remove_var("EDITOR");
        }
    }

    #[tokio::test]
    async fn edit_round_trips_through_the_editor() {
        // `cat` is the trivial editor: it copies the file back.
        assert_eq!(edit("cat", "hello").await.unwrap(), "hello");
        assert_eq!(edit("cat", "line1\nline2").await.unwrap(), "line1\nline2");
        // One trailing newline is stripped (editors always add one).
        assert_eq!(edit("cat", "hello\n").await.unwrap(), "hello");
    }

    #[tokio::test]
    async fn edit_failure_is_an_error() {
        assert!(edit("false", "x").await.is_err());
        assert!(edit("definitely-not-a-command-xyz", "x").await.is_err());
    }

    #[tokio::test]
    async fn edit_removes_the_temp_file() {
        // Deterministic via the known buffer path: the file is gone
        // after success AND after a failing editor.
        let path = std::env::temp_dir().join("automaton-edit-test-cleanup.txt");
        let _ = std::fs::remove_file(&path);
        edit_at(&path, "cat", "x").await.unwrap();
        assert!(!path.exists(), "the temp file must be removed");
        assert!(edit_at(&path, "false", "x").await.is_err());
        assert!(!path.exists(), "the temp file must be removed after a failure");
    }
}