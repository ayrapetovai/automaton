use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow, bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::analyst;
use crate::catalog::Catalog;
use crate::compaction;
use crate::config::Config;
use crate::editor;
use crate::fsm::Fsm;
use crate::gate::{self, GateDecision, GateState, LineReader, Mode};
use crate::input::Input;
use crate::journal::{self, Event, Journal};
use crate::llm::client::Client;
use crate::llm::types::{Message, ToolCall, ToolDef};
use crate::markdown;
use crate::mcp;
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
    /// The resolved tactic inputs (`--input` values + the analyst's
    /// parameters); `{inputs.*}` references in gates resolve against them.
    inputs: std::collections::HashMap<String, String>,
}

/// Terminal dialogue loop: read user input, stream the assistant's answer,
/// execute its tool calls until the assistant produces a plain answer.
pub async fn run(client: &Client, config: &Config, session: &mut Session) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    // MCP servers (stage 6, GRILLING 6.2–6.3): all configured servers start
    // here; a server that fails is reported and skipped — never fatal.
    let project_dir = std::env::current_dir().context("failed to determine the project directory")?;
    let mcp_configs = mcp::load_configs(mcp::user_config_path().as_deref(), &project_dir)?;
    let mut mcp = mcp::Manager::start(mcp_configs).await;

    let mut tactic_runtime = match &config.tactic {
        Some(path) => Some(activate_tactic(Path::new(path), config, session)?),
        None => None,
    };

    // Without an explicit tactic the analyst proposes one from the catalog
    // (GRILLING 4.2), confirmed by the user (GRILLING 4.4).
    let catalog = match &config.tactic {
        Some(_) => None,
        None => match Catalog::load(config.strategy.as_deref().map(Path::new)) {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                eprintln!("catalog: {error:#}; no tactic proposal is available");
                None
            }
        },
    };
    let mut proposed = false;
    // The dialogue input: raw mode on a TTY (press-immediate Ctrl+E),
    // the cooked line reader otherwise (piped input, Windows).
    let mut dialogue = Input::new();

    loop {
        print!("> ");
        std::io::stdout().flush()?;

        let line = if dialogue.is_tty() {
            // Raw mode: the reader echoes, handles Ctrl+E (the editor
            // handoff) and prints the newline itself on submit.
            dialogue.read_line_raw().await?
        } else {
            lines.next_line().await?
        };
        let Some(line) = line else {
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
        // `/edit`: compose the message in $EDITOR; the result is sent as
        // the user message verbatim — never re-scanned for commands.
        let message = if let Some(prefill) = editor::edit_command(input) {
            match compose_in_editor(&prefill).await {
                Ok(Some(text)) => text,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!("error: {error:#}");
                    continue;
                }
            }
        } else {
            input.to_string()
        };

        session.push(Message::User {
            content: message,
        });

        // The first message starts the analyst proposal (once, and only when
        // no tactic was given on the command line).
        if !proposed && tactic_runtime.is_none() {
            proposed = true;
            if let Some(catalog) = catalog.as_ref() {
                select_tactic(client, config, session, &mut lines, catalog, &mut tactic_runtime)
                    .await;
            }
        }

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

            let tool_defs = tool_defs(&tactic_runtime, &mcp);
            // Streaming markdown renderer (GRILLING 7.1–7.4): active only when
            // stdout is a terminal, `NO_COLOR` is unset and `--no-markdown` was
            // not passed; otherwise the raw delta path (byte-identical plain
            // output, so piped runs and the e2e suite are unaffected).
            let md_active = markdown::active(config.no_markdown);
            let mut md_stream = if md_active {
                Some(markdown::Stream::new(markdown::terminal_width(), true))
            } else {
                None
            };
            let reply = match client
                .stream_chat(
                    &config.model,
                    session.messages(),
                    Some(&tool_defs),
                    |text| {
                        if let Some(stream) = md_stream.as_mut() {
                            let mut buf = String::new();
                            stream.feed(text, &mut buf);
                            if !buf.is_empty() {
                                print!("{buf}");
                                let _ = std::io::stdout().flush();
                            }
                        } else {
                            print!("{text}");
                            let _ = std::io::stdout().flush();
                        }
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
            if let Some(stream) = md_stream.as_mut() {
                stream.finish();
            }

            let tool_calls = match &reply {
                Message::Assistant { tool_calls, .. } => tool_calls.clone().unwrap_or_default(),
                _ => Vec::new(),
            };
            session.push(reply);

            if tool_calls.is_empty() {
                // The renderer already ends its last line with a newline; the
                // raw path needs the explicit one to terminate the text.
                if !md_active {
                    println!();
                }
                break;
            }

            if !md_active {
                println!();
            }
            for call in &tool_calls {
                println!(
                    "[tool call] {}({})",
                    call.function.name, call.function.arguments
                );
                let result = dispatch_tool_call(
                    client,
                    config,
                    session,
                    &mut lines,
                    call,
                    &mut tactic_runtime,
                    &mut mcp,
                )
                .await;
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
    // Kill the MCP server subprocesses (GRILLING 6.3).
    mcp.shutdown().await;
    Ok(())
}

/// Loads and activates a tactic: validation, journal, FSM at the entry
/// state, tactic context in the system prompt.
fn activate_tactic(path: &Path, config: &Config, session: &mut Session) -> Result<TacticRuntime> {
    let loaded = tactic::load(path)?;
    activate(loaded, config.inputs.clone(), session)
}

/// Activates a parsed tactic with the given resolved inputs (the `--input`
/// values, or the analyst's parameters); seeds the tactic's input defaults
/// for anything not supplied, then validates the required inputs.
fn activate(
    loaded: tactic::Tactic,
    mut inputs: std::collections::HashMap<String, String>,
    session: &mut Session,
) -> Result<TacticRuntime> {
    // Input defaults (TACTIC_FORMAT.md): `--input` values and the
    // analyst's parameters win; a missing key falls back to the
    // tactic's default, if it declares one.
    tactic::seed_defaults(&loaded.inputs, &mut inputs);

    // Every required input must be filled before the workflow starts
    // (TACTIC_FORMAT.md: inputs are filled by the analyst or the user).
    let mut missing: Vec<&str> = loaded
        .inputs
        .iter()
        .filter(|(name, input)| input.required && !inputs.contains_key(*name))
        .map(|(name, _)| name.as_str())
        .collect();
    missing.sort_unstable();
    if !missing.is_empty() {
        bail!(
            "the tactic `{}` requires the input(s) {} — pass --input {}=<value>, \
             or let the analyst fill them in",
            loaded.tactic.id,
            missing
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", "),
            missing[0]
        );
    }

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
        inputs,
    };
    refresh_prompt(Some(&runtime), session);
    Ok(runtime)
}

/// The analyst proposal (GRILLING 4.2/4.4): the analyst selects a tactic
/// from the catalog; the user confirms by default — accept / replace tactic
/// / reject. On accept the tactic is activated with the analyst's
/// parameters as its inputs; the choice is journaled.
async fn select_tactic(
    client: &Client,
    config: &Config,
    session: &mut Session,
    lines: &mut LineReader,
    catalog: &Catalog,
    tactic: &mut Option<TacticRuntime>,
) {
    println!("[analyst] selecting a tactic for the request…");
    let proposal = match analyst::select(client, config, session.messages(), catalog).await {
        Ok(proposal) => proposal,
        Err(error) => {
            eprintln!("analyst selection failed ({error:#}); no tactic was activated");
            return;
        }
    };

    let tactic_id = proposal.tactic.trim();
    if tactic_id.is_empty() {
        println!("[analyst] no tactic in the catalog fits this request");
        return;
    }

    println!("[analyst] tactic `{tactic_id}`");
    if !proposal.justification.is_empty() {
        println!("    justification: {}", proposal.justification);
    }
    for (name, value) in &proposal.parameters {
        println!("    input `{name}` = {value}");
    }
    println!("    [Enter] accept   [a tactic id] replace   anything else rejects");

    let answer = match gate::prompt_user(lines, "    confirm:").await {
        Ok(answer) => answer,
        Err(error) => {
            eprintln!("failed to read the confirmation ({error:#}); no tactic was activated");
            return;
        }
    };

    let chosen = match answer.trim() {
        "" => tactic_id.to_string(),
        other => {
            if catalog.get(other).is_none() {
                println!("`{other}` is not in the catalog; no tactic was activated");
                return;
            }
            other.to_string()
        }
    };

    let Some(loaded) = catalog.get(&chosen).cloned() else {
        eprintln!("`{chosen}` could not be loaded; no tactic was activated");
        return;
    };

    // The user's `--input` values win over the analyst's parameters.
    let mut inputs = proposal.parameters.clone();
    inputs.extend(config.inputs.iter().map(|(k, v)| (k.clone(), v.clone())));

    let runtime = match activate(loaded, inputs, session) {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("activation failed ({error:#}); no tactic was activated");
            return;
        }
    };

    runtime.journal.record(&Event::AnalystSelected {
        tactic: chosen.clone(),
        justification: proposal.justification.clone(),
        parameters: proposal
            .parameters
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    });
    *tactic = Some(runtime);
    println!("[tactic] `{chosen}` activated");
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

/// The tools offered to the model: the base tools, `state_done` while a
/// tactic is active AND its workflow is not yet terminal (once the FSM
/// reached DONE/ABORTED the tool disappears — the model cannot fire a
/// redundant terminal `state_done`; the system prompt announces the
/// terminal state), plus every configured MCP server's tools (stage 6,
/// GRILLING 6.4).
fn tool_defs(tactic: &Option<TacticRuntime>, mcp: &mcp::Manager) -> Vec<ToolDef> {
    let mut defs = tools::tool_defs();
    if tactic
        .as_ref()
        .is_some_and(|runtime| !runtime.fsm.is_terminal())
    {
        defs.push(tools::state_done_def());
    }
    defs.extend(mcp.tool_defs());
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

/// Composes a message in `$EDITOR` (the `/edit` command): resolves the
/// editor (an error when `$EDITOR` is unset), opens it with `prefill`,
/// and returns the edited text — `None` when the result is empty, i.e.
/// there is nothing to send.
async fn compose_in_editor(prefill: &str) -> Result<Option<String>> {
    let command = editor::resolve_editor()?;
    let text = editor::edit(&command, prefill).await?;
    Ok(if text.trim().is_empty() {
        None
    } else {
        Some(text)
    })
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
    mcp: &mut mcp::Manager,
) -> String {
    match dispatch_tool(client, config, session, lines, call, tactic, mcp).await {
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
    mcp: &mut mcp::Manager,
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
        // MCP tools (stage 6, GRILLING 6.4–6.5): the fully-qualified
        // `mcp__<server>__<tool>` name is dispatched to the server; every
        // call to a known tool — successful, a tool-level error, or a
        // transport failure — is journaled for the mandatory gates. Only a
        // successful call opens a gate; an unknown name is not journaled
        // (there is nothing to attribute it to).
        name if name.starts_with(mcp::TOOL_PREFIX) => {
            let Some((server, tool)) = mcp.resolve(name) else {
                bail!("unknown MCP tool `{name}`");
            };
            match mcp.call_resolved(&server, &tool, args.clone()).await {
                Ok(outcome) => {
                    record_mcp_event(tactic, &server, &tool, !outcome.is_error, &args);
                    if outcome.is_error {
                        Ok(format!(
                            "MCP tool `{server}.{tool}` reported an error:\n{}",
                            outcome.text
                        ))
                    } else {
                        Ok(outcome.text)
                    }
                }
                Err(error) => {
                    record_mcp_event(tactic, &server, &tool, false, &args);
                    Err(error)
                }
            }
        }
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
        &runtime.inputs,
        &report,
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

/// Journals one MCP tool call (GRILLING 6.5: the mandatory gates
/// cross-check the journal for successful calls).
fn record_mcp_event(
    tactic: &Option<TacticRuntime>,
    server: &str,
    tool: &str,
    ok: bool,
    arguments: &serde_json::Value,
) {
    if let Some(runtime) = tactic {
        runtime.journal.record(&Event::ToolMcp {
            server: server.to_string(),
            tool: tool.to_string(),
            ok,
            arguments: tools::clip(&arguments.to_string(), 500),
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

    // sudo (GRILLING 6.1): limited to Linux/macOS; the command runs with the
    // terminal attached so sudo itself prompts for the password — the
    // password never passes through automaton's code.
    if tools::needs_sudo(command) {
        if cfg!(windows) {
            return Ok(
                "sudo is not available on Windows; run the command without \
                 privilege escalation or ask the user"
                    .to_string(),
            );
        }
        return tools::run_command_terminal(command).await;
    }

    tools::run_command(command).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A runtime on the built-in `fix_bug` fixture; the journal writes under
    /// a temp directory (the journal tests use the same pattern), the
    /// session name separating the two tests' files.
    fn runtime(session: &str) -> TacticRuntime {
        let dir = std::env::temp_dir().join(format!("automaton_ui_{}", std::process::id()));
        TacticRuntime {
            fsm: Fsm::new(tactic::parse(tactic::FIX_BUG).unwrap()).unwrap(),
            journal: Journal::open_at(&dir, session).unwrap(),
            gates: GateState::default(),
            inputs: Default::default(),
        }
    }

    fn offers_state_done(defs: &[ToolDef]) -> bool {
        defs.iter().any(|def| def.function.name == "state_done")
    }

    /// Walks the fixture FSM to the terminal state (reproduce → report →
    /// fix → verify → done).
    fn to_done(tactic: &mut TacticRuntime) {
        for _ in 0..4 {
            let current = tactic.fsm.current().to_string();
            let candidates = tactic.fsm.state_done_check(&current).unwrap();
            tactic.fsm.apply(&candidates[0].to).unwrap();
        }
    }

    #[tokio::test]
    async fn state_done_is_offered_while_the_workflow_runs() {
        let rt = runtime("offered");
        let mcp = mcp::Manager::start(vec![]).await;
        assert!(offers_state_done(&tool_defs(&Some(rt), &mcp)));
    }

    #[tokio::test]
    async fn state_done_disappears_in_a_terminal_state() {
        let mut rt = runtime("terminal");
        to_done(&mut rt);
        let mcp = mcp::Manager::start(vec![]).await;
        // The model cannot fire a redundant terminal `state_done`: once the
        // FSM is DONE the tool is no longer offered.
        assert!(!offers_state_done(&tool_defs(&Some(rt), &mcp)));
    }
}
