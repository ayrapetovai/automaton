use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow, bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};

use crate::config::Config;
use crate::fsm::Fsm;
use crate::journal::{self, Event, Journal};
use crate::llm::client::Client;
use crate::llm::types::{Message, ToolCall, ToolDef};
use crate::session::{self, Session};
use crate::subagent;
use crate::tactic;
use crate::tools;

type LineReader = Lines<BufReader<tokio::io::Stdin>>;

/// The runtime state of an active tactic: the FSM plus the session journal.
struct TacticRuntime {
    fsm: Fsm,
    journal: Journal,
}

/// Terminal dialogue loop: read user input, stream the assistant's answer,
/// execute its tool calls until the assistant produces a plain answer.
pub async fn run(client: &Client, config: &Config, session: &mut Session) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    let mut tactic_runtime = match &config.tactic {
        Some(path) => Some(activate_tactic(Path::new(path), session)?),
        None => None,
    };

    loop {
        print!("> ");
        std::io::stdout().flush()?;

        let Some(line) = lines.next_line().await? else {
            println!();
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        match input {
            "/quit" | "/exit" => break,
            "/abort" => {
                abort(&mut tactic_runtime, session);
                continue;
            }
            _ => {}
        }

        session.push(Message::User {
            content: input.to_string(),
        });

        // Agentic loop: the model may call tools until it produces a plain
        // answer.
        loop {
            let tool_defs = tool_defs(&tactic_runtime);
            let reply = match client
                .stream_chat(
                    &config.model,
                    session.messages(),
                    Some(&tool_defs),
                    |text| {
                        print!("{text}");
                        let _ = std::io::stdout().flush();
                    },
                )
                .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    break;
                }
            };

            let tool_calls = match &reply {
                Message::Assistant { tool_calls, .. } => tool_calls.clone().unwrap_or_default(),
                _ => Vec::new(),
            };
            session.push(reply);

            if tool_calls.is_empty() {
                println!();
                break;
            }

            println!();
            for call in &tool_calls {
                println!(
                    "[tool call] {}({})",
                    call.function.name, call.function.arguments
                );
                let result = dispatch_tool_call(
                    client,
                    config,
                    session.messages(),
                    &mut lines,
                    call,
                    &mut tactic_runtime,
                )
                .await;
                session.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: result,
                });
            }
            // A transition may have happened; refresh the tactic context.
            refresh_prompt(tactic_runtime.as_ref(), session);
        }
    }

    if let Some(runtime) = &tactic_runtime {
        runtime.journal.record(&Event::SessionEnd { reason: "quit" });
    }
    Ok(())
}

/// Loads and activates a tactic: validation, journal, FSM at the entry
/// state, tactic context in the system prompt.
fn activate_tactic(path: &Path, session: &mut Session) -> Result<TacticRuntime> {
    let loaded = tactic::load(path)?;
    let entry = loaded.tactic.entry.clone();
    let fsm = Fsm::new(loaded)?;
    let journal = Journal::open(&journal::new_session_id())?;
    journal.record(&Event::SessionStart {
        tactic: fsm.tactic().tactic.id.clone(),
        entry: entry.clone(),
    });
    journal.record(&Event::StateEntered { state: entry });
    let runtime = TacticRuntime { fsm, journal };
    refresh_prompt(Some(&runtime), session);
    Ok(runtime)
}

fn refresh_prompt(tactic: Option<&TacticRuntime>, session: &mut Session) {
    if let Some(runtime) = tactic {
        session.update_system(&format!(
            "{}\n\n{}",
            session::BASE_PROMPT,
            runtime.fsm.prompt_context()
        ));
    }
}

/// The tools offered to the model: the base tools, plus `state_done` while a
/// tactic is active.
fn tool_defs(tactic: &Option<TacticRuntime>) -> Vec<ToolDef> {
    let mut defs = tools::tool_defs();
    if tactic.is_some() {
        defs.push(tools::state_done_def());
    }
    defs
}

fn abort(tactic: &mut Option<TacticRuntime>, session: &mut Session) {
    match tactic.as_mut() {
        Some(runtime) => match runtime.fsm.abort() {
            Ok(()) => {
                runtime.journal.record(&Event::StateEntered {
                    state: tactic::ABORTED.to_string(),
                });
                refresh_prompt(tactic.as_ref(), session);
            }
            Err(error) => eprintln!("error: {error:#}"),
        },
        None => eprintln!("no tactic is loaded"),
    }
}

/// Executes one tool call and returns the tool-result content.
async fn dispatch_tool_call(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    call: &ToolCall,
    tactic: &mut Option<TacticRuntime>,
) -> String {
    match dispatch_tool(client, config, history, lines, call, tactic).await {
        Ok(result) => result,
        Err(error) => format!("error: {error:#}"),
    }
}

async fn dispatch_tool(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    call: &ToolCall,
    tactic: &mut Option<TacticRuntime>,
) -> Result<String> {
    let args: serde_json::Value = serde_json::from_str(&call.function.arguments)
        .context("invalid tool arguments JSON")?;
    match call.function.name.as_str() {
        "read_file" => {
            let path = tools::arg_str(&args, "path")?;
            let result = tools::read_file(path)?;
            record_file_event(tactic, "read", path);
            Ok(result)
        }
        "write_file" => {
            let path = tools::arg_str(&args, "path")?;
            let content = tools::arg_str(&args, "content")?;
            let result = tools::write_file(path, content)?;
            record_file_event(tactic, "write", path);
            Ok(result)
        }
        "run_command" => {
            let command = tools::arg_str(&args, "command")?;
            run_command_with_safety_check(client, config, history, lines, command).await
        }
        "state_done" => {
            let runtime = tactic
                .as_mut()
                .ok_or_else(|| anyhow!("no tactic is loaded"))?;
            let state_id = tools::arg_str(&args, "state_id")?;
            let report = tools::arg_str(&args, "report")?;
            let applied = runtime.fsm.state_done(state_id)?;
            runtime.journal.record(&Event::Transition {
                from: applied.from.clone(),
                to: applied.to.clone(),
                report: report.to_string(),
            });
            runtime.journal.record(&Event::StateEntered {
                state: applied.to.clone(),
            });
            Ok(format!(
                "transitioned: {} → {}. Continue in the new state; call the \
                 state_done tool when its work is complete.",
                applied.from, applied.to
            ))
        }
        other => bail!("unknown tool {other:?}"),
    }
}

fn record_file_event(tactic: &Option<TacticRuntime>, operation: &'static str, path: &str) {
    if let Some(runtime) = tactic {
        runtime.journal.record(&Event::ToolFile {
            operation,
            path: path.to_string(),
        });
    }
}

/// Runs a command after the safety check subagent verdict (MVP item 3):
/// not suspicious — run automatically; suspicious — show the subagent's
/// descriptions (command + each subcommand) and ask the user.
async fn run_command_with_safety_check(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    command: &str,
) -> Result<String> {
    println!("[safety check] {command}");
    let verdict = subagent::check_command(client, &config.safety_model, history, command)
        .await
        .map_err(|error| {
            anyhow!(
                "command safety check failed ({error:#}); the command was NOT executed"
            )
        })?;

    if verdict.suspicious {
        println!("[!] suspicious command: {}", verdict.description);
        for sub in &verdict.subcommands {
            println!("    - {}: {}", sub.command, sub.description);
        }
        if !verdict.reason.is_empty() {
            println!("    reason: {}", verdict.reason);
        }
        println!("    command: {command}");

        print!("    run it? [y/N] ");
        let _ = std::io::stdout().flush();
        // EOF at the prompt yields an empty answer — a refusal.
        let answer = lines
            .next_line()
            .await
            .context("failed to read the user's answer")?
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !matches!(answer.as_str(), "y" | "yes") {
            return Ok(
                "user rejected the command; do NOT run it; adjust your approach or ask the user"
                    .to_string(),
            );
        }
    }

    tools::run_command(command).await
}