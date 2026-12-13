# DESIGN — automaton: stage 0 decisions

Status: approved 2026-12-13 from the brainstorm (GRILLING.md).
Details and the trail of decisions: `GRILLING.md` (steps 1–5, the
"Subagents" section), `TACTIC_FORMAT.md` (tactic schema), `MAIN.md`
(vision, MVP, goals/non-goals). This document is the summary: what is already
decided and what is left for the code stage.

## 1. Positioning

- Automaton is a **harness**: it drives the dialogue with the LLM over the
  OpenAI API itself, it provides the LLM with tools (read/edit files, run
  commands) itself, and it shows the user the dialogue window itself. It is
  not a sidecar, not a plugin on top of someone else's harness.
- Language: **Rust**. Interface: text (CLI/terminal). Platforms: Linux,
  Windows, macOS. Distribution: a statically linked binary.
- LLM: OpenAI-compatible API (chat completions + tool calls), configurable
  base URL.

## 2. Key entities

| Entity | What it is |
|---|---|
| Session | one work stream of the user on a task |
| State | a task inside a tactic (`task` / `user` / `terminal`) |
| Transition | a change of state; trigger — an explicit LLM call |
| Gate | a check of transition admissibility; a transition can have several |
| Tactic | states + transitions + gates in one TOML file |
| Strategy | a catalog of tactics + a manifest (`strategy.toml`) |
| Work flow | a linear sequence of tactic instances, built by the analyst |

## 3. Finite state machine

- States and transitions are described in the tactic's TOML
  (`TACTIC_FORMAT.md`).
- **Transition trigger — option A:** the LLM calls the tool
  `state_done(state_id, report)`. There is no declarative condition language;
  "conditional" is expressed by gates.
- Gates of a transition = **AND**: the transition is performed when all have
  opened.
- Terminals: **DONE / ABORTED** (built-in).
- There are no glob restrictions on edits per state. Phase discipline is held
  by the mandatory **work report**: the report is checked by the analyst
  subagent, cross-checking its claims against the actual project files and
  the transition's gate conditions. A discrepancy → the gate does not open.

## 4. Gates

Three types (see `TACTIC_FORMAT.md`):

1. `command` — the harness executes it itself; success = rc==0; parameters:
   cwd (with references to `{inputs.*}`), timeout_sec (default 300), env
   (optional); output is clipped to a fixed limit.
2. `llm` — gate subagent verdict on the checkpoint.
3. `mcp` with `required = true` — the harness cross-checks the journal: the
   required MCP tool must have been called in the current state (MAIN.md
   requirement).

**Gate verdict = verdict + route**, the choice of route on deny is made by
the subagent itself:

- `allow`;
- `deny → retry_llm` — the LLM receives a structured correction (reason +
  what is required for the gate to open);
- `deny → ask_user` — escalation to the user (help / permit forcibly /
  interrupt).

Limit: 3 denied attempts in a row on one transition → the 4th always goes to
`ask_user` (a hard safety net); the counter resets on real progress.

Escalation modes (switched by the user, per session):

- `auto` (default) — the route is chosen by the gate; the 3-attempt safety
  net;
- `force_escalate` — every deny goes straight to `ask_user`;
- `no_escalate` — no escalations: the model is run through the gate until it
  passes or exhausts the limit (behavior when the limit is exhausted — decide
  at the code stage: candidates auto-pause / auto-abort). Resolved
  2026-12-13 (PLAN.md decision 1): auto-pause with a report; the session
  waits for `/gate override` or `/gate resume`.

Override: only a user command (`/gate override`), automatic bypass forbidden,
every override goes to the journal. Rolling back file edits is not done in
the MVP: "rollback" = "stay in the state and redo".

## 5. Summarization (compaction) — like opencode

Full description of the algorithm: `GRILLING.md`, step 2 (source:
anomalyco/opencode, `packages/core/src/session/compaction.ts`). Briefly:

- Triggers: auto (ceiling = window − 15%, at least 16k), overflow (shrink
  85/70/50/35%), manual `/compact`, background precompute 60k before the
  ceiling.
- The keep tail (~15k tokens) goes verbatim next to the summary.
- Request: the whole history as-is + an instruction prompt (for the
  prompt-cache); if it does not fit — a transcript with 5 clipping levels,
  the freshest exchange is never clipped; one NUDGE on an unfilled template.
- Fixed summary template: Objective / Requirements / Decisions / Work State
  (Completed/Active/Blocked) / Next Move / Relevant Files (≤15) / Important
  Context.
- Checkpoint: `<conversation-checkpoint><summary>…</summary>
  <recent-context>…</recent-context></conversation-checkpoint>`; with an old
  summary present — update mode (newer takes precedence over older).
- In automaton the checkpoint is the artifact the gate subagent receives.
  The session compaction subsystem is a separate subsystem, not part of the
  gate. Whether background precompute is needed in the MVP — decide at the
  code stage.

## 6. Subagents — one mechanism

All subagents are one mechanism: **a copy of the session + an extra task
(prompt) + a mandatory answer format automaton can parse** (on a mismatch —
one reminder, then an error).

- The degree of compression of the copied context is set by the role (gate —
  checkpoint; analyst — session context + repository).
- Model: the same OpenAI API as the main session, or another — configured
  separately per role.
- Roles: transition gate; analyst (tactic selection + report checking);
  summarization; user-request parsing (MAIN.md: question/command, grammar,
  links and files); command safety check (checks every LLM command; sudo is
  one of the cases).

## 7. Analyst

- Receives everything, including MCP; modifying project files is forbidden —
  writing is allowed only to `/tmp` (Linux/macOS) / `%TEMP%` (Windows).
- Choice: from the tactic catalog (metadata: description, `applies_when`,
  parameters). Outputs the list of tactics + parameters + justification for
  each.
- Flow: a linear sequence of tactic instances; forks live inside a tactic
  (its FSM). The analyst can be invoked on the fly — to add a tactic into the
  middle of the flow (with a journal entry).
- Confirmation: by default the user (accept / replace tactic / reject);
  auto-accept — an optional mode, disabled by default.

## 8. Session journal

- Append-only JSONL: `.automaton/sessions/<session_id>/journal.jsonl`.
- From the journal it must be clear: which decisions were made and why (gate
  verdicts, routes, reasons, user decisions, overrides, modes); what work
  flow was built (tactics, states, transitions); how much time and how many
  attempts the model spent on gates; which files were changed (file-tool
  events).
- Position: debugging and human audit, not a security barrier; hash chaining
  is deferred.

## 9. MVP (from MAIN.md, fixed 2026-12-13)

1. CLI dialogue loop (terminal, streaming).
2. OpenAI client: chat completions + tool calls, configurable base URL.
3. LLM tools: read file, write file, run command. Commands are checked by the
   command safety check subagent: not suspicious commands run without user
   confirmation; suspicious commands — the subagent produces a description of
   the command and of each subcommand, and asks the user for confirmation
   with these descriptions.
4. TOML tactic loader + FSM core (states, transitions, validation).
5. Gates: subagent verdictor on the checkpoint (allow / deny + route).
6. One built-in tactic (fix_bug).

Not in MVP: automatic strategy selector, ledger/audit beyond the journal.
Implemented after the MVP (stage 6, 2026-12-13): MCP client with mandatory
MCP gates, sudo (Linux/macOS only), `automaton install` for tactics from a
URL or file (GRILLING 6.1–6.6).

## 10. Open tails (decide at the code stage)

1. `no_escalate`: behavior when the limit is exhausted (auto-pause /
   auto-abort). Resolved 2026-12-13 (stage 4, PLAN.md decision 1):
   auto-pause with a report; the session waits for `/gate override` or
   `/gate resume`.
2. Storage: path of the user tactics directory; delivery of built-in tactics
   (compiled in / installation directory). Resolved 2026-12-13 (stage 5):
   `<config>/automaton/tactics` (`dirs` crate); built-ins compiled in via
   `include_str!`.
3. sudo on Windows (MAIN.md): WSL/Git Bash vs administrator vs Linux/macOS
   only. Resolved 2026-12-13 (stage 6, GRILLING 6.1): Linux/macOS only; on
   Windows a sudo command is refused with a clear message to the model.
4. Background precompute compaction in the MVP, or only lazy summarization.
   Resolved 2026-12-13 (stage 4): lazy only (§5).
5. Clipping limits for command-gate and llm-gate output (concrete numbers).
   Resolved 2026-12-13 (stage 4): command-gate output 16 KB (§4).

## 11. Stages after stage 0

| Stage | What | Result |
|---|---|---|
| 1 | Skeleton: cargo, CLI dialogue, OpenAI client (tool calls) | the LLM answers in the terminal |
| 2 | Tools: read/write file, run command + confirmation | the LLM works with the project |
| 3 | FSM core + TOML tactic loader | tactic as data |
| 4 | Gates: compaction + subagent verdictor + deny routes | rails work |
| 5 | Analyst + strategies + built-in tactics | MAIN.md in general |
| 6 | MCP client, sudo, downloading tactics from a repository | fullness |

Stage 6 is implemented (2026-12-13); details in PLAN.md and GRILLING 6.1–6.7.

## 12. Fullness (stage 6, fixed 2026-12-13)

- **MCP client** (`src/mcp.rs`): stdio transport, JSON-RPC 2.0
  newline-delimited (MCP spec 2025-06-18). Configuration: user-level
  `<config>/automaton/mcp.toml` + project-level `.automaton/mcp.toml`; on a
  name collision the project entry wins (GRILLING 6.2). All servers start at
  session start; a server that fails to start or hangs is reported and
  skipped — never fatal; a JSON-RPC call has a 30 s timeout; handshake
  `initialize` → `notifications/initialized` → `tools/list` (pagination via
  `nextCursor`); servers are killed at session end (GRILLING 6.3). Tools are
  offered to the LLM as `mcp__<server>__<tool>`, sanitized to
  `[A-Za-z0-9_-]`, truncated to 64 characters; the first definition wins
  collisions (GRILLING 6.4).
- **Mandatory MCP gates** (§4.3): a required `mcp` gate opens only if a
  successful call to `server.tool` is recorded in the session journal in the
  current state (`tool_mcp` events after the last `state_entered`; a failed
  call does not count). The tactic prompt context names the required MCP
  calls of the outgoing transitions; denial escalates (ask_user route).
- **sudo** (GRILLING 6.1): Linux/macOS only — on Windows a command using
  sudo is refused with a clear message returned to the model. Such commands
  run with stdin attached to the terminal so sudo itself prompts for the
  password; the password never passes through automaton's code. The command
  safety check still gates the command first.
- **`automaton install <url|path>`** (GRILLING 6.6): an http(s) URL is
  fetched, a local path is read; the content is parsed and validated as a
  tactic, then saved into the user tactics directory as `<tactic-id>.toml`
  (the catalog picks it up on the next run). An invalid tactic is never
  written.
- **Ledger**: deferred by explicit decision (GRILLING 6.7); the per-session
  journal remains the audit record.