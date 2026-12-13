use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow, bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::compaction;
use crate::config::Config;
use crate::fsm::Fsm;
use crate::gate::{self, GateDecision, GateState, LineReader, Mode};
use crate::journal::{self, Event, Journal};
use crate::llm::client::Client;
use crate::llm::types::{Message, ToolCall, ToolDef};
use crate::session::{self, Session};
use crate::subagent;
use crate::tactic;
use crate::tools;

/// The runtime state of an active tactic: the FSM, the session journal, and
/// the gate runtime (mode, attempt counters, pause/override state).
struct TacticRuntime {
    fsm: Fsm,
    journal: Journal,
    gates: GateState,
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
        if input == "/quit" || input == "/exit" {
            break;
        }
        if input == "/abort" {
            abort(&mut tactic_runtime, session);
            continue;
        }
        if input == "/compact" {
            manual_compact(client, config, session, &tactic_runtime).await;
            continue;
        }
        if let Some(command) = input.strip_prefix("/gate") {
            gate_command(command.trim(), session, &mut tactic_runtime);
            continue;
        }

        session.push(Message::User {
            content: input.to_string(),
        });

        // Agentic loop: the model may call tools until it produces a plain
        // answer.
        loop {
            // Lazy compaction: the auto ceiling before a main request
            // (GRILLING step 2.1; background precompute is deferred).
            if let Some(runtime) = tactic_runtime.as_mut() {
                compaction::maybe_auto(
                    client,
                    &config.summary_model,
                    config.context_window,
                    session,
                    &runtime.journal,
                )
                .await;
            }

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
                let result = dispatch_tool_call(client, config, session, &mut lines, call, &mut tactic_runtime).await;
                session.push(Message::Tool {
                    tool_call_id: call.id.clone(),
                    content: result,
                });
            }
            // A transition may have happened; refresh the tactic context.
            refresh_prompt(tactic_runtime.as_ref(), session);
            // A paused session waits for the user (/gate override|resume).
            if tactic_runtime.as_ref().is_some_and(|runtime| runtime.gates.paused) {
                break;
            }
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
    let runtime = TacticRuntime {
        fsm,
        journal,
        gates: GateState::default(),
    };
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

/// The manual compaction trigger (`/compact`, GRILLING step 2.1).
async fn manual_compact(client: &Client, config: &Config, session: &mut Session, tactic: &Option<TacticRuntime>) {
    let Some(runtime) = tactic.as_ref() else {
        eprintln!("compaction requires an active session journal; start automaton with --tactic");
        return;
    };
    if let Err(error) =
        compaction::compact(client, &config.summary_model, session, &runtime.journal).await
    {
        eprintln!("compaction failed: {error:#}");
    }
}

/// `/gate ...` user commands (GRILLING 3.3): mode switching, the forced
/// override, and resuming a paused session.
fn gate_command(command: &str, session: &mut Session, tactic: &mut Option<TacticRuntime>) {
    let Some(runtime) = tactic.as_mut() else {
        eprintln!("no tactic is loaded");
        return;
    };
    match command {
        "" => println!(
            "usage: /gate mode auto|force_escalate|no_escalate | /gate override | /gate resume"
        ),
        command if command.starts_with("mode ") => {
            let name = command["mode ".len()..].trim();
            match Mode::parse(name) {
                Some(mode) => {
                    runtime.gates.mode = mode;
                    runtime.journal.record(&Event::ModeChanged { mode: mode.as_str() });
                    println!("escalation mode: {}", mode.as_str());
                }
                None => eprintln!(
                    "unknown mode `{name}`; expected auto | force_escalate | no_escalate"
                ),
            }
        }
        "override" => match runtime.gates.pending.take() {
            Some((from, to)) => {
                // Only a user command forces a transition (GRILLING 3.3);
                // every override is written to the journal.
                if runtime.fsm.current() != from {
                    eprintln!(
                        "the pending transition `{from}` → `{to}` is stale (current state: {})",
                        runtime.fsm.current()
                    );
                    runtime.gates.pending = Some((from, to));
                    return;
                }
                match runtime.fsm.apply(&to) {
                    Ok(applied) => {
                        runtime.journal.record(&Event::Override {
                            from: applied.from.clone(),
                            to: applied.to.clone(),
                        });
                        runtime.journal.record(&Event::StateEntered {
                            state: applied.to.clone(),
                        });
                        runtime.gates.paused = false;
                        runtime.gates.attempts.reset();
                        refresh_prompt(Some(&*runtime), session);
                        println!("override: {} → {}", applied.from, applied.to);
                    }
                    Err(error) => eprintln!("error: {error:#}"),
                }
            }
            None => eprintln!("no pending transition to override"),
        },
        "resume" => {
            if !runtime.gates.paused {
                eprintln!("the session is not paused");
                return;
            }
            runtime.gates.paused = false;
            runtime.gates.attempts.reset();
            println!("resumed; the model may retry the transition");
        }
        other => eprintln!("unknown gate command `{other}`"),
    }
}

/// Executes one tool call and returns the tool-result content.
async fn dispatch_tool_call(
    client: &Client,
    config: &Config,
    session: &mut Session,
    lines: &mut LineReader,
    call: &ToolCall,
    tactic: &mut Option<TacticRuntime>,
) -> String {
    match dispatch_tool(client, config, session, lines, call, tactic).await {
        Ok(result) => result,
        Err(error) => format!("error: {error:#}"),
    }
}

async fn dispatch_tool(
    client: &Client,
    config: &Config,
    session: &mut Session,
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
            note_progress(tactic);
            Ok(result)
        }
        "run_command" => {
            let command = tools::arg_str(&args, "command")?;
            let result = run_command_with_safety_check(
                client,
                config,
                session.messages(),
                lines,
                command,
            )
            .await?;
            note_progress(tactic);
            Ok(result)
        }
        "state_done" => state_done(client, config, session, lines, args, tactic).await,
        other => bail!("unknown tool {other:?}"),
    }
}

/// The `state_done` flow: validate, lazily compact when a gate needs the
/// checkpoint, evaluate the gates, apply the decision.
async fn state_done(
    client: &Client,
    config: &Config,
    session: &mut Session,
    lines: &mut LineReader,
    args: serde_json::Value,
    tactic: &mut Option<TacticRuntime>,
) -> Result<String> {
    let runtime = tactic.as_mut().ok_or_else(|| anyhow!("no tactic is loaded"))?;
    if runtime.gates.paused {
        bail!(
            "the session is paused after gate exhaustion; use /gate override to \
             force the transition or /gate resume to let the model retry"
        );
    }
    let state_id = tools::arg_str(&args, "state_id")?;
    let report = tools::arg_str(&args, "report")?;
    let candidates = runtime
        .fsm
        .state_done_check(state_id)
        .map_err(anyhow::Error::msg)?;

    // Lazy compaction on a gate request (PLAN.md decision 4): the llm gates
    // receive the checkpoint; on failure the gate falls back to the clipped
    // transcript tail.
    let needs_checkpoint = candidates.iter().any(|candidate| {
        candidate
            .gate
            .iter()
            .any(|gate| matches!(gate, crate::tactic::Gate::Llm { .. }))
    });
    if needs_checkpoint {
        compaction::maybe_auto(
            client,
            &config.summary_model,
            config.context_window,
            session,
            &runtime.journal,
        )
        .await;
    }

    let decision = gate::evaluate(
        client,
        config,
        session.messages(),
        lines,
        &mut runtime.fsm,
        &runtime.journal,
        &mut runtime.gates,
        &candidates,
    )
    .await?;

    match decision {
        GateDecision::Allow(to) => {
            let applied = runtime.fsm.apply(&to)?;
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
        GateDecision::RetryLlm(correction) => Ok(correction),
        GateDecision::Paused(reason) => Err(anyhow!(reason)),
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

/// Real progress resets the denied-attempt counters (GRILLING 3.2: the
/// counter resets if the work actually progressed).
fn note_progress(tactic: &mut Option<TacticRuntime>) {
    if let Some(runtime) = tactic.as_mut() {
        runtime.gates.attempts.reset();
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

        // EOF at the prompt yields an empty answer — a refusal.
        let answer = gate::prompt_user(lines, "    run it? [y/N]")
            .await
            .context("failed to read the user's answer")?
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
