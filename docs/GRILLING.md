# GRILLING — stage 0: automaton design

Working order: we go through the steps top to bottom. Each step is a decision
recorded right here (status + conclusion). Code is written only after all
steps of stage 0 are closed.

## Step 1. Tactic file format — CLOSED (2026-12-13)

- Format: **TOML** (accepted, brainstorm 2026-12-13).
- Schema: `docs/TACTIC_FORMAT.md` — agreed, all 6 questions resolved:
  - states: `[[state]]` (id, title, kind: task/user/terminal, goal);
  - transitions: `[[transition]]` (from/to), trigger — an explicit LLM call
    `state_done(state_id, report)` (option A), no declarative conditions;
  - gates: three types — `command` (rc==0; cwd/timeout_sec/env, output
    clipping), `llm` (subagent verdict + route, 3.1–3.3), `mcp` (required —
    cross-check against the journal); several gates = AND;
  - tactic input: `[inputs.*]` — typed parameters, filled in by the analyst;
  - there are NO state glob restrictions; instead there is a mandatory work
    report, checked by the analyst subagent against the files and gate
    conditions;
  - terminals DONE/ABORTED; `applies_when` — free text; version — `version`.

## Step 2. Gate protocol: context summarization — CLOSED (2026-12-13)

Requirement (from MAIN.md): the gate subagent receives a summarization of the
session context; the summarization is the same one the opencode agent does.

Step task: analyze the opencode code (https://github.com/anomalyco/opencode)
and produce a general description of the summarization algorithm, so it can
be ported into automaton.

Conclusion (analysis 2026-12-13, repository anomalyco/opencode, clone:
%TEMP%\opencode-src; key files: `packages/core/src/session/compaction.ts`,
`compaction-background.ts`, `compaction-subagents.ts`,
`packages/schema/src/config/compaction.ts`).

## The opencode summarization algorithm (general description)

Summarization in opencode is called **compaction**. It is not "compress the
context when there is no room left", but a managed cycle with thresholds, a
keep tail and checkpoints.

### 1. When it runs (triggers)

- **auto**: the context has reached the ceiling = model window − buffer
  (by default 15% of the window, but at least 16k tokens of reserve).
- **overflow**: the provider rejected the request as too long — then the goal
  of the next attempt is lower: 85% → 70% → 50% → 35% of the rejected
  request's size.
- **manual**: the user's `/compact` command.
- **background (precompute)**: when less than 60k tokens remain before the
  ceiling, summarization is started in the background ahead of time (it takes
  30–60 s to write); the result is held "in reserve" and mixed in at the next
  real compaction, if the tail has not grown too much since (≤ 40% of the
  budget).

### 2. What is summarized and what is kept verbatim

- The history is split into the **summarized part** and the **tail** (`keep`,
  by default 15k tokens) — the most recent messages go verbatim next to the
  summary.
- If everything fits into the tail — only the latest exchange (user +
  replies) is kept.
- The tail is sent to the model as text, not as structured messages.

### 3. How the request to the model is built

- **The whole history is sent as-is** (messages are not edited) + a
  summarization instruction prompt is appended at the end. This is done so
  the request reuses the provider's prompt cache (the prefix does not
  change).
- If the history still does not fit — it is sent as a **text transcript**,
  and the exchange entries are clipped step by step, oldest first, 5 levels:
  whole → clip tool outputs → remove tool outputs and clip tool inputs → only
  the user's text (clipped) → skip the exchange. Clipping keeps 2000
  characters from the start and from the end. The freshest exchange is never
  clipped.
- If the model's reply did not fill in the required template — one "nudge"
  (NUDGE) with a reminder, then an error.

### 4. Summary template (fixed structure)

The model must produce Markdown with sections (inapplicable ones may be
omitted):

- `## Objective` — 1–2 sentences on what the user is trying to accomplish;
- `## Requirements` — constraints, preferences, scope boundaries;
- `## Decisions` — decisions already made and why;
- `## Work State` — decomposition of the objective into smaller goals:
  `### Completed` / `### Active` / `### Blocked`;
- `## Next Move` — ordered list of next actions;
- `## Relevant Files` — at most 15 files/directories needed to continue the
  work, with a reason for each;
- `## Important Context` — facts without which one cannot continue and cannot
  easily find on one's own.

Prompt rules: concise, single-line bullets; do not restate what the next
agent can recover from the code; **preserve exactly** file paths, symbol
names, commands, error strings, URLs, identifiers; carry forward only
unanswered user questions (verbatim); preserve workflow state
(uncommitted/committed/pushed/merged); do not mention that the context was
compacted; do not continue the task and do not call tools; do not describe
instructions and settings that were given to the assistant rather than told
by the user (AGENTS.md etc.) — the next agent receives those separately.

### 5. Update instead of recreating (checkpoints)

- If the history already contains a previous summary, the prompt switches to
  **update mode**: "update the existing checkpoint into one consolidated
  summary". Newer always takes precedence over older; completed work is moved
  out of Active, resolved questions are removed, contradicting old material
  is overwritten.
- The result is stored as a single checkpoint message of the form:

      <conversation-checkpoint>
        <summary>…summary…</summary>
        <recent-context>…tail verbatim…</recent-context>
      </conversation-checkpoint>

  and it sits at the beginning of the context in place of the old messages;
  new messages follow.
- Scheme: `[S1 + tail][new messages] → [S2 over the whole history + new
  tail]`. Summarization covers the WHOLE history, including the old summary's
  tail.

### 6. Who writes the summary

- A separate `compaction` agent with its own model (configurable), otherwise
  the session model. For providers with "native" compaction, their mechanism
  is used.
- All calls are billed into the session's usage.

### What this means for automaton (port draft)

- The automaton gate subagent receives not the raw history but a
  **checkpoint** (`<summary>` + `<recent-context>`) — the same artifact as in
  opencode.
- This means automaton needs its own session compaction mechanism: threshold,
  keep tail, summary template, update mode. It is a separate subsystem, not
  part of the gate.
- Questions to discuss: which keep tail the gate needs (a smaller one may
  suffice for it than for the main session); who pays for background
  summarizations; whether precompute is needed in the MVP or only lazy
  summarization on gate demand.

## Step 3. Gate protocol: behavior on deny — CLOSED (2026-12-13)

### 3.1 Gate verdict and route on deny — DECISION ACCEPTED (2026-12-13)

The gate subagent returns not just allow/deny but a **verdict + route**, and
the choice of route on deny is made by the subagent itself:

- `allow` — the transition is permitted;
- `deny → retry_llm` (option A): the transition is not performed, the LLM in
  the current state receives a structured correction: the reason for the
  refusal + what is required for the gate to open. The opencode pattern: the
  call is not executed, the reason goes to the model as a correction.
- `deny → ask_user` (option B): escalation to the user — the reason is shown
  and the user is asked: help the LLM / permit forcibly / interrupt the task.

Guidelines for choosing the route (to be baked into the gate prompt, refined
during implementation):
- `retry_llm` — when the reason is mechanical and fixable by the LLM itself
  (tests not run, artifact missing, verification step skipped);
- `ask_user` — when the deny requires a user decision/authority (scope
  change, dangerous command, vague requirements) or the LLM has already
  received the same deny several times in a row (the gate sees the attempt
  history in the checkpoint).

Rolling back the LLM's actions inside a state (undoing file edits) — NOT done
in the MVP: "rollback" = "stay in the state and redo". Git rollback mechanics
are a separate feature, if needed.

### 3.2 Attempt limit and escalation — DECISION ACCEPTED (2026-12-13)

Up to 3 denied attempts in a row on one transition → the 4th one **always**
goes to `ask_user` (a hard safety net, even if the gate out of inertia picks
retry_llm). The counter resets if the work actually progressed (visible in
the journal).

### 3.3 Forced override and escalation modes — DECISION ACCEPTED (2026-12-13)

Override:
- Only a user command (e.g. `/gate override`); there is no automatic
  override without the user; every override is written to the journal.

Escalation modes — switched by the user (a command in the dialogue), they
apply to the session:
- `auto` (default behavior): the route on deny is chosen by the gate
  subagent (3.1); the hard safety net of 3.2 — the 4th attempt always goes to
  `ask_user`.
- `force_escalate`: every deny goes straight to `ask_user`, without attempts
  to send it back to the LLM.
- `no_escalate`: no escalations at all — automaton runs the model through the
  gate until it passes or exhausts the limit (3.2). What happens when the
  limit is exhausted without escalation — to be clarified during
  implementation (candidates: auto-pause of the session with a report to the
  user / auto-abort); it is written to the journal.
  RESOLVED (2026-12-13, PLAN.md decision 1): auto-pause with a report to
  the user — the session waits for `/gate override` or `/gate resume`; the
  pause is written to the journal.

### 3.4 Transition journal — DECISION ACCEPTED (2026-12-13)

Form: append-only JSONL, `.automaton/sessions/<session_id>/journal.jsonl`
in the project root.

The journal is the session logs, from which one can understand:

- which decisions were made and why (gate verdicts, routes, reasons, user
  decisions on ask_user, overrides, escalation modes);
- what work flow was built (tactic/strategy selection, state entries/exits,
  transition sequence);
- how much time and how many attempts the model spent on gates (gate call
  timings, attempt numbers, denied-attempt counters);
- which files were changed during the work (LLM file-tool events: path,
  operation).

Also written: tactic selection, gate calls (input, verdict, route, reason),
overrides, finish. Position: the journal in the MVP is for debugging and
human audit, not a security barrier; hash chaining is deferred.

## Step 4. Analyst protocol — CLOSED (2026-12-13)

### 4.1 Analyst subagent context and rights — DECISION ACCEPTED (2026-12-13)

The analyst receives **everything**, including MCP tools. One restriction:
file-modification operations inside the project are **not available** to it —
it may write only to `/tmp` (Linux/macOS) or `%TEMP%` (Windows). Reading the
project, searching the code, MCP calls — allowed. (The practical meaning:
the analyst can assemble and check code fragments in a temporary folder but
does not touch the repository.)

### 4.2 How it formulates the choice — DECISION ACCEPTED (2026-12-13)

Selection from the tactic catalog, not a constructor from scratch. Each
tactic's file carries metadata (name, description, when applicable,
parameters). The analyst outputs: the list of tactics in order of application
+ parameters + justification for each.

### 4.3 How tactics are joined into a flow — DECISION ACCEPTED (2026-12-13)

A linear sequence of tactic instances
`[{tactic, parameters, justification}, …]`; forks live inside a tactic (its
FSM), not between tactics. The analyst can be invoked on the fly — to add a
tactic into the middle of the flow (MAIN.md: "Redis optimization"), with a
journal entry.

### 4.4 Who confirms the flow — DECISION ACCEPTED (2026-12-13)

The user confirms by default — a summary (flow + justifications) and commands
accept / replace tactic / reject. Auto-accept without showing — an optional
mode, disabled by default.

## Subagents: one mechanism — DECISION ACCEPTED (2026-12-13)

All automaton subagents are the same mechanism: **a copy of the session + an
extra task (task prompt) + a mandatory answer format that automaton can
parse** (structured output; on a format mismatch — one reminder (like
opencode's NUDGE), then an error).

- The degree of compression of the copied context is set by the role: the
  gate subagent receives the checkpoint (summarization + tail, step 2); the
  analyst receives the session context + the repository and read-only/MCP
  tools (4.1).
- A subagent may call the same OpenAI API as the main session LLM, or a
  different LLM — the model is configured separately for each role (gate /
  analyst / summarization / user-request parsing).
- Roles in automaton: transition gate (verdict + route), analyst (tactic
  selection and work-report checking, 4.1 + step 1 question 2), summarization
  (compaction), user-request parsing (MAIN.md: question/command, grammar,
  links and files), command safety check (checks every LLM command; sudo is
  one of the cases — see "Command check" below).

Checking the work report (the decision on step 1 question 2) is the role of
the "analyst"; since the subagent mechanism is unified, no separate entity is
needed for this.

### Command check — DECISION ACCEPTED (2026-12-13)

Every command the LLM requests to run passes the command safety check
subagent before execution (the mechanism of this section: session copy +
task + mandatory parseable answer format):

- not suspicious — the command runs without asking the user;
- suspicious — the subagent produces a description of the whole command and
  of each subcommand, and asks the user for confirmation with these
  descriptions.

This replaces the earlier MVP formulation "commands only with user
confirmation". The criteria for "suspicious" are tuned at the code stage.

## Step 5. Stage 0 outcome — CLOSED (2026-12-13)

- All decisions are consolidated in `docs/DESIGN.md`. Stage 0 is complete; we
  can start stage 1 (harness skeleton: cargo, CLI dialogue, OpenAI client).

- All steps 1–4 are closed, the decisions are consolidated into one design
  document (docs/DESIGN.md).
- After that — stage 1 (harness skeleton: cargo, CLI dialogue, OpenAI client).

## Stage 5 implementation — CLOSED (2026-12-13)

Code-stage decisions for the analyst + strategies + built-in tactic, adopted
while implementing stage 5 (PLAN.md):

### 5.1 When the analyst runs — DECISION ACCEPTED (2026-12-13)

The analyst proposal runs once, on the **first user message**, and only when
no tactic was given on the command line (`--tactic` wins and skips the
proposal entirely). The catalog is assembled at startup: the built-in
`fix_bug` (compiled in, decision 2), the user tactics directory
`<config>/automaton/tactics` (decision 3, via the `dirs` crate), and — when
`--strategy <dir>` is given — the strategy directory's tactics plus manifest
validation (every tactic the manifest references must resolve; a missing one
is a startup error). On an id collision the later source wins: strategy
directory > user directory > built-in. Broken tactic files are reported and
skipped so one bad file cannot kill the session.

### 5.2 The confirmation prompt — DECISION ACCEPTED (2026-12-13)

GRILLING 4.4 (user confirms by default: accept / replace tactic / reject) is
realized as one inline prompt showing the proposal (tactic id, justification,
parameters): **Enter** accepts, **a catalog tactic id** replaces, **anything
else** rejects. The accepted choice is journaled (`analyst_selected` with the
justification and parameters). A failed analyst call or an empty proposal
("no tactic fits") leaves the session tactic-free — the dialogue continues
without a workflow.

### 5.3 Input resolution — DECISION ACCEPTED (2026-12-13)

The analyst's parameters become the tactic inputs. The user's `--input`
values **win** over the analyst's parameters (the user speaks last).
Activation validates that every required input is filled — a missing one is
a clear error listing the inputs and the `--input KEY=<value>` remedy, and no
tactic is activated (fail closed, consistent with the gate philosophy).

### 5.4 The work-report check inside gate evaluation — DECISION ACCEPTED

TACTIC_FORMAT.md 1a (the report is checked by the analyst subagent against
the actual project state) is wired into `gate::evaluate`: a candidate
transition whose declared gates all open is then checked by the analyst; a
discrepancy — or a failed check — closes the transition (fail closed) and is
journaled as a `gate_denied` with gate name `report_check`, route
`retry_llm`, and the discrepancy list in the reason. The analyst receives
the state goal, the report, and the transition's gate descriptions.

### 5.5 Analyst rights — DECISION ACCEPTED (2026-12-13)

GRILLING 4.1 (read-only in the project, writes only to the temp directory)
is realized with the tool subset `read_file` + `write_file`; every
`write_file` call is checked against the system temp directory (lexical
normalization of `..`, symlink-tolerant). **Command execution is not offered
to the analyst in the MVP** — a shell cannot be confined to read-only without
OS-level sandboxing (deferred; the analyst assembles and checks fragments in
the temp folder, as 4.1 anticipates). The analyst loop is capped at 25 tool
rounds.
