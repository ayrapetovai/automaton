//! Transition gates (DESIGN.md §4, GRILLING.md 3.1–3.3): the harness
//! evaluates the gates of a transition when the LLM calls `state_done`;
//! several gates on a transition are AND. An llm gate is a subagent verdict
//! + route; a command gate is executed by the harness; an mcp gate is
//! cross-checked against the journal (MCP itself arrives in stage 6).

use std::collections::HashMap;
use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::io::{BufReader, Lines};

use crate::analyst;
use crate::compaction;
use crate::config::Config;
use crate::fsm::Fsm;
use crate::journal::{Event, Journal};
use crate::llm::client::Client;
use crate::llm::types::Message;
use crate::subagent;
use crate::tactic::{Gate, Transition};
use crate::tools;

pub type LineReader = Lines<BufReader<tokio::io::Stdin>>;

/// The command-gate output limit (PLAN.md decision 5: 16 KB, head + tail).
const GATE_OUTPUT_CLIP: usize = 16 * 1024;

/// Up to 3 denied attempts in a row on one transition; the 4th always
/// escalates (GRILLING 3.2).
const MAX_DENIED_ATTEMPTS: u32 = 3;

/// The escalation mode of a session (GRILLING 3.3), switched by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The route on deny is chosen by the gate subagent; the 3-attempt
    /// safety net applies.
    #[default]
    Auto,
    /// Every deny goes straight to ask_user.
    ForceEscalate,
    /// No escalations: retry_llm until the limit is exhausted, then the
    /// session auto-pauses (PLAN.md decision 1).
    NoEscalate,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "auto" => Some(Mode::Auto),
            "force_escalate" => Some(Mode::ForceEscalate),
            "no_escalate" => Some(Mode::NoEscalate),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::ForceEscalate => "force_escalate",
            Mode::NoEscalate => "no_escalate",
        }
    }
}

/// The route a gate subagent suggests on deny (GRILLING 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    RetryLlm,
    AskUser,
}

/// The route actually taken after the mode and the attempt limit are
/// applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedRoute {
    RetryLlm,
    AskUser,
    /// Only in `no_escalate`: the limit is exhausted, the session pauses.
    Pause,
}

impl ResolvedRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            ResolvedRoute::RetryLlm => "retry_llm",
            ResolvedRoute::AskUser => "ask_user",
            ResolvedRoute::Pause => "pause",
        }
    }
}

/// Applies the escalation mode and the hard safety net (GRILLING 3.2–3.3):
/// - `force_escalate`: every deny goes to ask_user;
/// - `no_escalate`: no ask_user ever; the 4th denial pauses the session;
/// - `auto`: the gate's route, but the 4th denial always goes to ask_user.
///
/// `attempt` is the 1-based number of this denied attempt.
fn resolve_route(mode: Mode, route: Route, attempt: u32) -> ResolvedRoute {
    let limit_exhausted = attempt > MAX_DENIED_ATTEMPTS;
    match mode {
        Mode::ForceEscalate => ResolvedRoute::AskUser,
        Mode::NoEscalate => {
            if limit_exhausted {
                ResolvedRoute::Pause
            } else {
                ResolvedRoute::RetryLlm
            }
        }
        Mode::Auto => {
            if limit_exhausted || route == Route::AskUser {
                ResolvedRoute::AskUser
            } else {
                ResolvedRoute::RetryLlm
            }
        }
    }
}

/// The denied-attempt counters, per `(from, to)` transition (GRILLING 3.2).
/// Reset when the model actually progresses (a command ran or a file was
/// written between denials).
#[derive(Debug, Default)]
pub struct Attempts {
    counts: HashMap<(String, String), u32>,
}

impl Attempts {
    /// Records a denial and returns the 1-based attempt number.
    pub fn record(&mut self, from: &str, to: &str) -> u32 {
        let counter = self.counts.entry((from.to_string(), to.to_string())).or_insert(0);
        *counter += 1;
        *counter
    }

    pub fn count(&self, from: &str, to: &str) -> u32 {
        self.counts
            .get(&(from.to_string(), to.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Clears the counter of a transition that opened.
    pub fn clear(&mut self, from: &str, to: &str) {
        self.counts.remove(&(from.to_string(), to.to_string()));
    }

    /// Clears all counters (real progress was made).
    pub fn reset(&mut self) {
        self.counts.clear();
    }
}

/// The gate runtime state of a session.
#[derive(Debug, Default)]
pub struct GateState {
    pub mode: Mode,
    pub attempts: Attempts,
    /// Set when the `no_escalate` limit is exhausted; `state_done` is blocked
    /// until `/gate override` or `/gate resume`.
    pub paused: bool,
    /// The transition awaiting a user decision (`/gate override`).
    pub pending: Option<(String, String)>,
}

/// The outcome of one gate.
enum GateOutcome {
    Pass,
    Deny(GateOutcomeDetail),
}

/// The decision of a `state_done` evaluation.
pub enum GateDecision {
    /// All gates of the target transition opened; apply it.
    Allow(String),
    /// The transition is denied; the correction goes to the model as the
    /// tool result (GRILLING 3.1 option A).
    RetryLlm(String),
    /// The `no_escalate` limit is exhausted; the session paused.
    Paused(String),
}

/// The journal gate name of the analyst work-report check.
const REPORT_CHECK_GATE: &str = "report_check";

/// Evaluates the gates of the candidate transitions (in declaration order);
/// the first candidate whose gates all open — and whose work report the
/// analyst confirms — is allowed. On a denial the route is resolved (mode +
/// safety net) and ask_user may escalate inline.
///
/// With several candidates, only the first denied candidate's `(from, to)`
/// pair carries the attempt counter — deterministic and matches the
/// single-transition case exactly.
pub async fn evaluate(
    client: &Client,
    config: &Config,
    history: &[Message],
    lines: &mut LineReader,
    fsm: &mut Fsm,
    journal: &Journal,
    gates: &mut GateState,
    inputs: &HashMap<String, String>,
    report: &str,
    candidates: &[Transition],
) -> Result<GateDecision> {
    let from = fsm.current().to_string();
    let mut first_denial: Option<(String, GateOutcomeDetail)> = None;

    for candidate in candidates {
        let to = candidate.to.clone();
        let attempt = gates.attempts.count(&from, &to) + 1;
        let mut denial: Option<GateOutcomeDetail> = None;
        for gate in &candidate.gate {
            match run_gate(client, config, inputs, journal, history, fsm, report, gate, &from, &to, attempt).await? {
                GateOutcome::Pass => {}
                GateOutcome::Deny(detail) => {
                    denial = Some(detail);
                    break; // one denial closes the transition (AND)
                }
            }
        }
        let denial = match denial {
            Some(detail) => Some(detail),
            None => {
                // All declared gates opened; the analyst subagent checks the
                // work report before the transition is applied
                // (TACTIC_FORMAT.md 1a). A discrepancy — or a failed check —
                // closes the transition (fail closed).
                match analyst::check_report(
                    client,
                    config,
                    history,
                    &report_situation(fsm, candidate, report),
                )
                .await
                {
                    Ok(verdict) if verdict.matches => {
                        gates.attempts.clear(&from, &to);
                        return Ok(GateDecision::Allow(to));
                    }
                    Ok(verdict) => Some(report_denial(verdict)),
                    Err(error) => Some(GateOutcomeDetail {
                        gate: REPORT_CHECK_GATE.to_string(),
                        reason: format!(
                            "the report check failed ({error:#}); treated as a discrepancy"
                        ),
                        route: Route::RetryLlm,
                        requirement: Some(
                            "the work report must be confirmed by the analyst".to_string(),
                        ),
                        output: None,
                    }),
                }
            }
        };
        if let Some(detail) = denial {
            if first_denial.is_none() {
                first_denial = Some((to, detail));
            }
        }
    }

    let Some((to, denial)) = first_denial else {
        bail!("no candidate transitions to evaluate");
    };
    let attempt = gates.attempts.record(&from, &to);
    let resolved = resolve_route(gates.mode, denial.route, attempt);
    journal.record(&Event::GateDenied {
        from: from.clone(),
        to: to.clone(),
        gate: denial.gate.clone(),
        attempt,
        route: resolved.as_str(),
        reason: denial.reason.clone(),
    });

    match resolved {
        ResolvedRoute::RetryLlm => {
            gates.pending = Some((from.clone(), to.clone()));
            Ok(GateDecision::RetryLlm(correction(
                &denial,
                &from,
                &to,
                attempt,
                None,
            )))
        }
        ResolvedRoute::AskUser => {
            gates.pending = Some((from.clone(), to.clone()));
            match ask_user(lines, &denial, &from, &to, attempt).await? {
                UserChoice::Help(guidance) => Ok(GateDecision::RetryLlm(correction(
                    &denial,
                    &from,
                    &to,
                    attempt,
                    guidance,
                ))),
                UserChoice::Permit => {
                    journal.record(&Event::UserDecision {
                        gate: denial.gate.clone(),
                        decision: "permit",
                    });
                    Ok(GateDecision::Allow(to))
                }
                UserChoice::Abort => {
                    journal.record(&Event::UserDecision {
                        gate: denial.gate.clone(),
                        decision: "abort",
                    });
                    fsm.abort()?;
                    journal.record(&Event::StateEntered {
                        state: crate::tactic::ABORTED.to_string(),
                    });
                    Ok(GateDecision::RetryLlm(
                        "the workflow was aborted by the user at the gate escalation; \
                         no further transitions are possible"
                            .to_string(),
                    ))
                }
            }
        }
        ResolvedRoute::Pause => {
            gates.paused = true;
            gates.pending = Some((from.clone(), to.clone()));
            let reason = format!(
                "the gate limit is exhausted: 3 denied attempts in a row on the \
                 transition `{from}` → `{to}` in no_escalate mode; the session is \
                 paused. Use /gate override to force the transition or /gate resume \
                 to let the model retry."
            );
            journal.record(&Event::Paused {
                reason: reason.clone(),
            });
            println!("[paused] {reason}");
            Ok(GateDecision::Paused(reason))
        }
    }
}

/// The details of a denied gate (shared by the route resolution and the
/// correction text).
struct GateOutcomeDetail {
    gate: String,
    reason: String,
    route: Route,
    requirement: Option<String>,
    /// Command-gate output (clipped), shown to the LLM.
    output: Option<String>,
}

/// The structured correction sent to the model on a deny (GRILLING 3.1
/// option A: the reason + what is required for the gate to open).
fn correction(
    denial: &GateOutcomeDetail,
    from: &str,
    to: &str,
    attempt: u32,
    guidance: Option<String>,
) -> String {
    let mut text = format!(
        "the transition `{from}` → `{to}` was denied by gate `{}` (denial {attempt} \
         of {MAX_DENIED_ATTEMPTS}; the next denial escalates to the user).\n\
         reason: {}\n",
        denial.gate, denial.reason
    );
    if let Some(requirement) = &denial.requirement {
        text.push_str(&format!("required to open the gate: {requirement}\n"));
    }
    if let Some(output) = &denial.output {
        text.push_str(&format!("command output:\n{output}\n"));
    }
    if let Some(guidance) = guidance {
        text.push_str(&format!("the user adds: {guidance}\n"));
    }
    text.push_str(
        "Stay in the current state, address the denial, and call state_done again \
         when the work is genuinely complete.",
    );
    text
}

/// Runs one gate.
async fn run_gate(
    client: &Client,
    config: &Config,
    inputs: &HashMap<String, String>,
    journal: &Journal,
    history: &[Message],
    fsm: &Fsm,
    report: &str,
    gate: &Gate,
    from: &str,
    to: &str,
    attempt: u32,
) -> Result<GateOutcome> {
    match gate {
        Gate::Command {
            name,
            command,
            cwd,
            timeout_sec,
            env,
        } => Ok(command_gate(inputs, name, command, cwd.as_deref(), *timeout_sec, env.as_ref()).await),
        Gate::Llm { name, check } => {
            llm_gate(client, config, history, name, check, from, to, attempt).await
        }
        Gate::Mcp {
            name,
            server,
            tool,
            required,
        } => Ok(mcp_gate(journal, name, server, tool, *required)),
        Gate::Check { name, check } => {
            // The analyst verifies the criterion against the actual files
            // the LLM wrote in the current state (the journal's work
            // record) — the result of the work, not the report about it.
            // A failed check is fail closed, like the report check.
            let situation =
                check_gate_situation(fsm, report, check, &journal.current_state_writes());
            Ok(match analyst::check_work(client, config, history, &situation).await {
                Ok(verdict) if verdict.matches => GateOutcome::Pass,
                Ok(verdict) => GateOutcome::Deny(check_denial(name, check, verdict)),
                Err(error) => GateOutcome::Deny(GateOutcomeDetail {
                    gate: name.to_string(),
                    reason: format!("the work check failed ({error:#}); treated as unmet"),
                    route: Route::RetryLlm,
                    requirement: Some(check.to_string()),
                    output: None,
                }),
            })
        }
    }
}

/// The denial of the analyst work-report check (TACTIC_FORMAT.md 1a).
fn report_denial(verdict: analyst::ReportVerdict) -> GateOutcomeDetail {
    verdict_denial(
        REPORT_CHECK_GATE.to_string(),
        &verdict,
        "discrepancies:",
        "make the report match the actual project state".to_string(),
        "the report does not match the project state",
    )
}

/// The denial of a `check` gate: the analyst's work verdict, with the
/// criterion as the requirement.
fn check_denial(name: &str, check: &str, verdict: analyst::ReportVerdict) -> GateOutcomeDetail {
    verdict_denial(
        name.to_string(),
        &verdict,
        "unmet:",
        check.to_string(),
        "the work does not satisfy the gate criterion",
    )
}

/// Assembles a denial from an analyst verdict: its reason plus the item
/// list, the requirement text, and the fallback reason.
fn verdict_denial(
    gate: String,
    verdict: &analyst::ReportVerdict,
    list_label: &str,
    requirement: String,
    fallback: &str,
) -> GateOutcomeDetail {
    let mut reason = verdict.reason.clone();
    if !verdict.discrepancies.is_empty() {
        if !reason.is_empty() {
            reason.push('\n');
        }
        reason.push_str(list_label);
        for item in &verdict.discrepancies {
            reason.push_str(&format!("\n  - {item}"));
        }
    }
    if reason.is_empty() {
        reason = fallback.to_string();
    }
    GateOutcomeDetail {
        gate,
        reason,
        route: Route::RetryLlm,
        requirement: Some(requirement),
        output: None,
    }
}

/// The situation block for the analyst's report check: the current state,
/// the report, and the transition's gates.
fn report_situation(fsm: &Fsm, transition: &Transition, report: &str) -> String {
    let mut situation = String::new();
    if let Some(state) = fsm.current_state() {
        situation.push_str(&format!(
            "Current state: {} — {}\nGoal: {}\n",
            state.id, state.title, state.goal
        ));
    }
    situation.push_str(&format!("The LLM reports:\n{report}\n"));
    situation.push_str(&format!(
        "The transition `{}` → `{}` opens only if the report is true. \
         Gates on the transition:\n",
        fsm.current(),
        transition.to
    ));
    for gate in &transition.gate {
        situation.push_str(&format!("  - {}\n", describe_gate(gate)));
    }
    situation
}

/// The situation block for the analyst's work check (the `check` gate):
/// the current state and goal, the criterion, the files the LLM wrote in
/// the current state (the journal's work record), and the report.
fn check_gate_situation(fsm: &Fsm, report: &str, check: &str, writes: &[String]) -> String {
    let mut situation = String::new();
    if let Some(state) = fsm.current_state() {
        situation.push_str(&format!(
            "Current state: {} — {}\nGoal: {}\n",
            state.id, state.title, state.goal
        ));
    }
    situation.push_str(&format!("The gate criterion:\n{check}\n"));
    situation.push_str("Files the LLM wrote in this state:\n");
    if writes.is_empty() {
        situation.push_str("  (none)\n");
    }
    for path in writes {
        situation.push_str(&format!("  {path}\n"));
    }
    situation.push_str(&format!("The LLM reports:\n{report}\n"));
    situation
}

fn describe_gate(gate: &Gate) -> String {
    match gate {
        Gate::Command { name, command, .. } => {
            format!("command `{name}`: `{command}` (success = exit code 0)")
        }
        Gate::Llm { name, check } => format!("llm `{name}`: {check}"),
        Gate::Mcp {
            name,
            server,
            tool,
            required,
        } => format!("mcp `{name}`: {server}.{tool} (required: {required})"),
        Gate::Check { name, check } => format!("check `{name}`: {check}"),
    }
}

/// The command gate: the harness executes the command itself; success is
/// rc == 0 (TACTIC_FORMAT.md). Output is clipped to the gate limit.
async fn command_gate(
    inputs: &HashMap<String, String>,
    name: &str,
    command: &str,
    cwd: Option<&str>,
    timeout_sec: Option<u64>,
    env: Option<&HashMap<String, String>>,
) -> GateOutcome {
    // The command and the cwd may reference {inputs.*} (resolved from the
    // session inputs: --input values, analyst parameters).
    let command = match resolve_inputs(command, inputs) {
        Ok(resolved) => resolved,
        Err(error) => {
            return GateOutcome::Deny(GateOutcomeDetail {
                gate: name.to_string(),
                reason: error,
                route: Route::RetryLlm,
                requirement: None,
                output: None,
            })
        }
    };
    let cwd = match cwd {
        Some(template) => match resolve_inputs(template, inputs) {
            Ok(resolved) => Some(resolved),
            Err(error) => {
                return GateOutcome::Deny(GateOutcomeDetail {
                    gate: name.to_string(),
                    reason: error,
                    route: Route::RetryLlm,
                    requirement: None,
                    output: None,
                })
            }
        },
        None => None,
    };

    let (code, output) = run_gate_command(&command, cwd.as_deref(), env, timeout_sec).await;
    if code == 0 {
        GateOutcome::Pass
    } else {
        GateOutcome::Deny(GateOutcomeDetail {
            gate: name.to_string(),
            reason: format!("the command exited with code {code}"),
            route: Route::RetryLlm,
            requirement: None,
            output: Some(output),
        })
    }
}

/// Resolves `{inputs.NAME}` references against the session inputs.
fn resolve_inputs(
    template: &str,
    inputs: &HashMap<String, String>,
) -> std::result::Result<String, String> {
    let mut resolved = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{inputs.") {
        resolved.push_str(&rest[..start]);
        let after = &rest[start + "{inputs.".len()..];
        let Some(end) = after.find('}') else {
            return Err(format!("unterminated {{inputs.*}} reference in `{template}`"));
        };
        let key = &after[..end];
        match inputs.get(key) {
            Some(value) => resolved.push_str(value),
            None => {
                return Err(format!(
                    "the command references the unset input `{key}`; pass --input {key}=<value>"
                ))
            }
        }
        rest = &after[end + 1..];
    }
    resolved.push_str(rest);
    Ok(resolved)
}

/// Runs a gate command with cwd/env/timeout; returns (exit code, clipped
/// output). Never fails on a nonzero exit — the code is the verdict.
async fn run_gate_command(
    command: &str,
    cwd: Option<&str>,
    env: Option<&HashMap<String, String>>,
    timeout_sec: Option<u64>,
) -> (i32, String) {
    let timeout = Duration::from_secs(timeout_sec.unwrap_or(300));
    let (program, flag) = tools::command_shell();
    let mut builder = tokio::process::Command::new(program);
    builder
        .arg(flag)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        builder.current_dir(cwd);
    }
    if let Some(env) = env {
        builder.envs(env);
    }

    let child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return (-1, format!("failed to spawn `{command}`: {error}"));
        }
    };

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(result) => match result {
            Ok(output) => output,
            Err(error) => {
                return (-1, format!("failed to run `{command}`: {error}"));
            }
        },
        Err(_) => {
            return (
                -1,
                format!(
                    "the command timed out after {}s and was killed",
                    timeout.as_secs()
                ),
            );
        }
    };

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    let code = output.status.code().unwrap_or(-1);
    (code, tools::clip(&text, GATE_OUTPUT_CLIP))
}

/// The mcp gate (GRILLING 6.5): a required gate opens only if a successful
/// call to `server.tool` is recorded in the session journal **in the current
/// state** (TACTIC_FORMAT.md: "was the given MCP tool called in the current
/// state") — MAIN.md: "Automaton checks whether the LLM called the required
/// MCP or did the work on its own". A failed call does not count; a missing
/// call denies with the precise reason and escalates. A non-required gate
/// passes.
fn mcp_gate(journal: &Journal, name: &str, server: &str, tool: &str, required: bool) -> GateOutcome {
    if !required {
        return GateOutcome::Pass;
    }
    if journal.has_mcp_call_in_current_state(server, tool) {
        return GateOutcome::Pass;
    }
    GateOutcome::Deny(GateOutcomeDetail {
        gate: name.to_string(),
        reason: format!(
            "the required MCP tool `{server}.{tool}` was not called in the current state"
        ),
        route: Route::AskUser,
        requirement: Some(format!(
            "the LLM must call the MCP tool `{server}.{tool}` (the server must be \
             configured in mcp.toml and running), or the user permits the transition \
              forcibly"
        )),
        output: None,
    })
}

/// The gate subagent role (DESIGN.md §6: one mechanism — a copy of the
/// session, compressed to the checkpoint for this role, plus a task).
const GATE_ROLE: &str = "\
You are the transition gate subagent of automaton. You judge whether a \
transition of the workflow may open, given the session checkpoint and the \
gate's check question. You are strict: a transition opens only when the \
check is genuinely satisfied by the work described in the checkpoint.";

/// The mandatory answer format of the gate subagent (GRILLING 3.1: verdict +
/// route; the route guidelines are baked in).
const GATE_OUTPUT_FORMAT: &str = "\
Respond with ONLY a JSON object, no prose, no code fences:
{
  \"verdict\": \"allow\" or \"deny\",
  \"route\": \"retry_llm\" or \"ask_user\" (required when the verdict is deny; \
ignored when allow),
  \"reason\": \"why the transition opens or is denied; 1-2 sentences\",
  \"requirement\": \"what exactly is required for the gate to open (on deny)\"
}

Choose the route on deny:
- retry_llm — the reason is mechanical and fixable by the LLM itself (tests \
not run, artifact missing, verification step skipped);
- ask_user — the deny requires a user decision or authority (scope change, \
dangerous command, vague requirements) or the LLM already received the same \
deny several times in a row.";

/// The parsed gate verdict.
#[derive(Debug, Deserialize)]
struct GateVerdict {
    verdict: VerdictKind,
    #[serde(default)]
    route: Option<RouteKind>,
    reason: String,
    #[serde(default)]
    requirement: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerdictKind {
    Allow,
    Deny,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RouteKind {
    RetryLlm,
    AskUser,
}

/// The llm gate: the gate subagent verdict on the checkpoint (DESIGN.md
/// §4: the gate receives the checkpoint, not the raw history).
async fn llm_gate(
    client: &Client,
    config: &Config,
    history: &[Message],
    name: &str,
    check: &str,
    from: &str,
    to: &str,
    attempt: u32,
) -> Result<GateOutcome> {
    let task = format!(
        "Transition: `{from}` → `{to}`.\n\
         Denied attempt number: {attempt} of {MAX_DENIED_ATTEMPTS} (the 4th \
         denial escalates to the user regardless of your route).\n\
         Check question:\n{check}\n\n{GATE_OUTPUT_FORMAT}"
    );
    let context = vec![
        Message::System {
            content: GATE_ROLE.to_string(),
        },
        Message::User {
            content: compaction::gate_context(history),
        },
    ];
    let value = subagent::ask_json(client, &config.gate_model, &context, &task)
        .await
        .with_context(|| format!("the llm gate `{name}` failed"))?;
    let verdict: GateVerdict = serde_json::from_value(value)
        .with_context(|| format!("the llm gate `{name}` verdict does not match the format"))?;

    match verdict.verdict {
        VerdictKind::Allow => Ok(GateOutcome::Pass),
        VerdictKind::Deny => Ok(GateOutcome::Deny(GateOutcomeDetail {
            gate: name.to_string(),
            reason: verdict.reason,
            route: match verdict.route {
                Some(RouteKind::AskUser) => Route::AskUser,
                _ => Route::RetryLlm,
            },
            requirement: verdict.requirement,
            output: None,
        })),
    }
}

/// The user's choice at an ask_user escalation (GRILLING 3.1 option B: help
/// the LLM / permit forcibly / interrupt the task).
enum UserChoice {
    /// Send the correction back; the optional text is the user's guidance.
    Help(Option<String>),
    Permit,
    Abort,
}

/// Prints a prompt, flushes, and reads one trimmed line; EOF yields an
/// empty answer.
pub(crate) async fn prompt_user(lines: &mut LineReader, prompt: &str) -> Result<String> {
    print!("{prompt} ");
    std::io::stdout().flush()?;
    Ok(lines
        .next_line()
        .await?
        .unwrap_or_default()
        .trim()
        .to_string())
}

/// Asks the user inline; EOF at the prompt means "help" (the safe default —
/// nothing is forced through).
async fn ask_user(
    lines: &mut LineReader,
    denial: &GateOutcomeDetail,
    from: &str,
    to: &str,
    attempt: u32,
) -> Result<UserChoice> {
    println!(
        "[gate `{}` denied the transition `{from}` → `{to}` (denial {attempt})]",
        denial.gate
    );
    println!("    reason: {}", denial.reason);
    if let Some(requirement) = &denial.requirement {
        println!("    required to open: {requirement}");
    }
    println!(
        "    [h] help the LLM (send the denial back)   [p] permit the transition   [a] abort"
    );
    let answer = prompt_user(lines, "    choice [h/p/a]:")
        .await
        .context("failed to read the user's gate decision")?;
    match answer.to_lowercase().as_str() {
        "p" => Ok(UserChoice::Permit),
        "a" => Ok(UserChoice::Abort),
        "" | "h" => Ok(UserChoice::Help(None)),
        // Any other text is the user's guidance, passed on verbatim.
        _ => Ok(UserChoice::Help(Some(answer))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parse_roundtrip() {
        assert_eq!(Mode::parse("auto"), Some(Mode::Auto));
        assert_eq!(Mode::parse("force_escalate"), Some(Mode::ForceEscalate));
        assert_eq!(Mode::parse("no_escalate"), Some(Mode::NoEscalate));
        assert_eq!(Mode::parse("magic"), None);
        assert_eq!(Mode::default(), Mode::Auto);
        assert_eq!(Mode::NoEscalate.as_str(), "no_escalate");
    }

    #[test]
    fn auto_mode_follows_the_gate_route_with_the_safety_net() {
        // Denials 1-3: the gate's route.
        assert_eq!(
            resolve_route(Mode::Auto, Route::RetryLlm, 1),
            ResolvedRoute::RetryLlm
        );
        assert_eq!(
            resolve_route(Mode::Auto, Route::RetryLlm, 3),
            ResolvedRoute::RetryLlm
        );
        assert_eq!(
            resolve_route(Mode::Auto, Route::AskUser, 1),
            ResolvedRoute::AskUser
        );
        // The 4th denial always escalates (GRILLING 3.2).
        assert_eq!(
            resolve_route(Mode::Auto, Route::RetryLlm, 4),
            ResolvedRoute::AskUser
        );
    }

    #[test]
    fn force_escalate_goes_straight_to_the_user() {
        assert_eq!(
            resolve_route(Mode::ForceEscalate, Route::RetryLlm, 1),
            ResolvedRoute::AskUser
        );
        assert_eq!(
            resolve_route(Mode::ForceEscalate, Route::RetryLlm, 4),
            ResolvedRoute::AskUser
        );
    }

    #[test]
    fn no_escalate_retries_until_the_limit_then_pauses() {
        assert_eq!(
            resolve_route(Mode::NoEscalate, Route::AskUser, 1),
            ResolvedRoute::RetryLlm
        );
        assert_eq!(
            resolve_route(Mode::NoEscalate, Route::RetryLlm, 3),
            ResolvedRoute::RetryLlm
        );
        assert_eq!(
            resolve_route(Mode::NoEscalate, Route::RetryLlm, 4),
            ResolvedRoute::Pause
        );
    }

    #[test]
    fn attempts_are_counted_per_transition() {
        let mut attempts = Attempts::default();
        assert_eq!(attempts.record("a", "b"), 1);
        assert_eq!(attempts.record("a", "b"), 2);
        assert_eq!(attempts.record("a", "c"), 1); // another pair
        assert_eq!(attempts.count("a", "b"), 2);
        attempts.clear("a", "b");
        assert_eq!(attempts.count("a", "b"), 0);
        attempts.record("a", "c");
        attempts.reset(); // real progress
        assert_eq!(attempts.count("a", "c"), 0);
    }

    #[test]
    fn resolve_inputs_substitutes_and_reports_missing() {
        let mut inputs = HashMap::new();
        inputs.insert("repo_root".to_string(), "/tmp/repo".to_string());
        assert_eq!(
            resolve_inputs("{inputs.repo_root}/src", &inputs).unwrap(),
            "/tmp/repo/src"
        );
        assert_eq!(resolve_inputs("plain", &inputs).unwrap(), "plain");
        let error = resolve_inputs("{inputs.missing}", &inputs).unwrap_err();
        assert!(error.contains("missing"), "unexpected error: {error}");
        assert!(error.contains("--input"), "unexpected error: {error}");
    }

    #[test]
    fn correction_carries_reason_requirement_and_output() {
        let denial = GateOutcomeDetail {
            gate: "tests_pass".to_string(),
            reason: "the command exited with code 1".to_string(),
            route: Route::RetryLlm,
            requirement: Some("all tests green".to_string()),
            output: Some("test failure".to_string()),
        };
        let text = correction(&denial, "fix", "verify", 2, None);
        assert!(text.contains("`fix` → `verify`"));
        assert!(text.contains("tests_pass"));
        assert!(text.contains("denial 2 of 3"));
        assert!(text.contains("the command exited with code 1"));
        assert!(text.contains("all tests green"));
        assert!(text.contains("test failure"));

        let with_guidance = correction(&denial, "fix", "verify", 2, Some("use -q".to_string()));
        assert!(with_guidance.contains("the user adds: use -q"));
    }

    #[test]
    fn required_mcp_gate_checks_the_journal() {
        let dir = std::env::temp_dir().join(format!("automaton_gate_mcp_{}", std::process::id()));
        let journal = Journal::open_at(&dir, "s").unwrap();

        // Enter the state the gate checks; no call yet: a required gate denies
        // with the precise reason.
        journal.record(&Event::StateEntered {
            state: "fix".to_string(),
        });
        match mcp_gate(&journal, "mcp_used", "semantic-memory", "code_search", true) {
            GateOutcome::Deny(detail) => {
                assert!(detail.reason.contains("semantic-memory.code_search"));
                assert!(detail.reason.contains("current state"));
                assert_eq!(detail.route, Route::AskUser);
            }
            _ => panic!("a required mcp gate must deny without the call"),
        }

        // A successful call recorded in the current state opens the gate.
        journal.record(&Event::ToolMcp {
            server: "semantic-memory".to_string(),
            tool: "code_search".to_string(),
            ok: true,
            arguments: "{}".to_string(),
        });
        assert!(matches!(
            mcp_gate(&journal, "mcp_used", "semantic-memory", "code_search", true),
            GateOutcome::Pass
        ));
        // Non-required gates pass regardless.
        assert!(matches!(
            mcp_gate(&journal, "mcp_used", "s", "t", false),
            GateOutcome::Pass
        ));

        // Entering a new state resets the check (TACTIC_FORMAT.md: the call
        // must belong to the current state).
        journal.record(&Event::StateEntered {
            state: "verify".to_string(),
        });
        assert!(matches!(
            mcp_gate(&journal, "mcp_used", "semantic-memory", "code_search", true),
            GateOutcome::Deny(_)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_gate_passes_on_zero_exit() {
        let inputs = HashMap::new();
        match command_gate(&inputs, "ok", "true", None, None, None).await {
            GateOutcome::Pass => {}
            _ => panic!("`true` must open the gate"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_gate_denies_with_output_on_failure() {
        let inputs = HashMap::new();
        match command_gate(&inputs, "fail", "echo oops >&2; exit 3", None, None, None).await {
            GateOutcome::Deny(detail) => {
                assert!(
                    detail.reason.contains("code 3"),
                    "unexpected reason: {}",
                    detail.reason
                );
                assert!(detail.output.as_deref().is_some_and(|o| o.contains("oops")));
            }
            _ => panic!("a failing command must close the gate"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_gate_clips_its_output() {
        let inputs = HashMap::new();
        // ~111 KB of output: over the 16 KB gate limit, so the denial must
        // carry the clip marker and stay bounded.
        match command_gate(&inputs, "big", "seq 1 20000; exit 3", None, None, None).await {
            GateOutcome::Deny(detail) => {
                let output = detail.output.unwrap();
                assert!(
                    output.contains("[clipped:"),
                    "the gate output must carry the clip marker"
                );
                assert!(
                    output.len() < 17_000,
                    "clipped output must stay near the 16 KB limit, got {} bytes",
                    output.len()
                );
            }
            _ => panic!("a failing command must close the gate"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_gate_honors_cwd_inputs() {
        let mut inputs = HashMap::new();
        inputs.insert("dir".to_string(), "/tmp".to_string());
        match command_gate(&inputs, "cwd", "test -d .", Some("{inputs.dir}"), None, None).await {
            GateOutcome::Pass => {}
            _ => panic!("the resolved cwd must work"),
        }
        match command_gate(&inputs, "cwd", "true", Some("{inputs.nope}"), None, None).await {
            GateOutcome::Deny(detail) => {
                assert!(detail.reason.contains("nope"), "unexpected: {}", detail.reason);
            }
            _ => panic!("an unset input must close the gate"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_gate_resolves_inputs_in_the_command() {
        let mut inputs = HashMap::new();
        inputs.insert("echo_cmd".to_string(), "true".to_string());
        match command_gate(&inputs, "cmd", "{inputs.echo_cmd}", None, None, None).await {
            GateOutcome::Pass => {}
            _ => panic!("the resolved command must run"),
        }
        match command_gate(&inputs, "cmd", "{inputs.nope}", None, None, None).await {
            GateOutcome::Deny(detail) => {
                assert!(detail.reason.contains("nope"), "unexpected: {}", detail.reason);
            }
            _ => panic!("an unset input in the command must close the gate"),
        }
    }

    #[test]
    fn report_situation_describes_state_report_and_gates() {
        let parsed = crate::tactic::parse(crate::tactic::FIX_BUG).unwrap();
        let transition = parsed.transition[0].clone();
        let fsm = Fsm::new(parsed).unwrap();
        let situation = report_situation(&fsm, &transition, "did the work");
        assert!(situation.contains("Current state: reproduce"));
        assert!(situation.contains("did the work"));
        assert!(situation.contains("command `repro_exists`"));
    }

    #[test]
    fn describe_gate_covers_the_check_gate() {
        let gate = Gate::Check {
            name: "g".to_string(),
            check: "the work is done".to_string(),
        };
        assert_eq!(describe_gate(&gate), "check `g`: the work is done");
    }

    #[test]
    fn check_gate_situation_lists_goal_criterion_writes_and_report() {
        let parsed = crate::tactic::parse(crate::tactic::FIX_BUG).unwrap();
        let fsm = Fsm::new(parsed).unwrap();
        let writes = vec!["src/a.rs".to_string()];
        let situation =
            check_gate_situation(&fsm, "did the work", "every line commented", &writes);
        assert!(situation.contains("Current state:"));
        assert!(situation.contains("every line commented"));
        assert!(situation.contains("Files the LLM wrote in this state:"));
        assert!(situation.contains("src/a.rs"));
        assert!(situation.contains("did the work"));

        let empty = check_gate_situation(&fsm, "no files", "criterion", &[]);
        assert!(empty.contains("(none)"));
        assert!(!empty.contains("src/a.rs"));
    }

    #[test]
    fn check_denial_carries_the_analyst_verdict() {
        let verdict = analyst::ReportVerdict {
            matches: false,
            reason: "two lines are uncommented".to_string(),
            discrepancies: vec!["src/a.rs:12".to_string()],
        };
        let denial = check_denial("g", "the criterion", verdict);
        assert_eq!(denial.gate, "g");
        assert!(denial.reason.contains("two lines are uncommented"));
        assert!(denial.reason.contains("src/a.rs:12"));
        assert_eq!(denial.route, Route::RetryLlm);
        assert_eq!(denial.requirement.as_deref(), Some("the criterion"));

        // A silent verdict falls back to the generic reason.
        let silent = analyst::ReportVerdict {
            matches: false,
            reason: String::new(),
            discrepancies: Vec::new(),
        };
        let denial = check_denial("g", "the criterion", silent);
        assert_eq!(denial.reason, "the work does not satisfy the gate criterion");
    }
}
