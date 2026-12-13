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

## Stage 6 implementation — CLOSED (2026-12-13)

Decisions for the fullness stage (MCP, sudo, tactic download; the ledger is
deferred by explicit user decision 2026-12-13).

### 6.1 sudo — DECISION ACCEPTED (2026-12-13, user)

**Limited to Linux/macOS** (the MAIN.md open question resolves to the third
option). On Windows a command using sudo is refused with a clear message
returned to the model (it can adapt). Mechanism: a command using sudo runs
with its stdin attached to the terminal, so **sudo itself prompts for the
password** — the password never passes through automaton's code (no
password handling, no raw-terminal mode, no extra dependency). The safety
check subagent still gates the command first (privilege escalation is one of
the suspicious criteria, PLAN.md decision 6).

### 6.2 MCP configuration — DECISION ACCEPTED (2026-12-13, user)

`~/.config/automaton/mcp.toml` (user level, via the `dirs` crate) **plus**
the project-level `.automaton/mcp.toml` when present; on a name collision the
project entry wins (same precedence spirit as the tactic catalog). Transport:
**stdio** (the dominant MCP deployment): the server is a subprocess,
JSON-RPC 2.0 messages newline-delimited over stdin/stdout (MCP spec
2025-06-18, verified against the specification on Context7); stderr is
discarded (logging only per the spec).

### 6.3 MCP lifecycle — DECISION ACCEPTED

All configured servers start at session start (the tools list must be known
before the first request); a server that fails to start or hangs is reported
and skipped — **never fatal** (the session continues without its tools). A
JSON-RPC call has a 30 s timeout. Handshake per the spec: `initialize` →
`notifications/initialized` → `tools/list` (pagination followed via
`nextCursor`). Servers are killed at session end.

### 6.4 MCP tool naming — DECISION ACCEPTED

An MCP tool `tool` of server `server` is offered to the LLM as
`mcp__<server>__<tool>`, sanitized to `[A-Za-z0-9_-]` and truncated to the
OpenAI 64-character tool-name limit. Collisions after sanitization are
accepted as an MVP limitation (the first definition wins).

### 6.5 Mandatory MCP gates — DECISION ACCEPTED

A required `mcp` gate opens **only if a successful call to `server.tool` is
recorded in the session journal in the current state** (`tool_mcp` events;
TACTIC_FORMAT.md: "was the given MCP tool called in the current state; if not
→ the gate is closed"; MAIN.md: "Automaton checks whether the LLM called the
required MCP or did the work on its own"). A call counts only if it was
recorded after the last `state_entered` — entering a state resets the check,
so a call from a previous state does not satisfy a later gate; a failed call
does not count. Otherwise the gate denies with the precise reason and
escalates (ask_user route, as in stage 4). Non-required gates pass. The
tactic prompt context mentions the required MCP calls of the outgoing
transitions, so the model knows to make them before `state_done`. The
built-in `fix_bug` tactic's mcp gate becomes `required = true` as its
stage-4 comment anticipated.

(Implementation note, 2026-12-13: the first draft of this entry paraphrased
the check as "called in this session", dropping the "current state"
qualifier; the implementation was corrected to the per-state semantics the
spec states in two places — TACTIC_FORMAT.md and DESIGN.md §4 — rather than
weakening the spec.)

### 6.6 Tactic installation — DECISION ACCEPTED (2026-12-13, user)

`automaton install <url|path>`: an http(s) URL is fetched, a local path is
read; the content is parsed and validated as a tactic, then saved into the
user tactics directory as `<tactic-id>.toml` (the catalog picks it up on the
next run). An invalid tactic is never written.

### 6.7 Ledger — DEFERRED (2026-12-13, user)

"ledger/audit beyond journal" is dropped from stage 6 by explicit decision;
the per-session journal remains the audit record.

### 6.8 Stage-6 review hardening (2026-12-13)

Best-practice review of the stage-6 code (plus the OpenAI client) before the
commit; fixes applied:

- **Process lifetime** (`tools.rs`, `mcp.rs`): tokio does not kill a child
  when it is dropped (`kill_on_drop` defaults to false), so a timed-out
  command kept running — the "was killed" message was a lie — and an MCP
  server orphaned on an abnormal session end. Both spawn paths now set
  `kill_on_drop(true)` (only the direct child is killed, not detached
  grandchildren — noted in the code).
- **Server-initiated MCP requests** (GRILLING 6.3): the MVP does not carry
  out server requests, but JSON-RPC expects a reply — silence would make the
  server wait forever. The client now answers them with a `-32601` error.
- **Transport failures are journaled** (GRILLING 6.5/6.7): the dispatch
  comment claimed "every call is journaled", but a transport failure
  (timeout, dead server) was not. `Manager::call` is split into `resolve` +
  `call_resolved`; every call to a known tool is now journaled — successful,
  tool-level error, or transport failure (`ok=false`; only a successful call
  opens a mandatory gate). An unknown tool name is not journaled (nothing to
  attribute it to).
- **`automaton install` hardening** (GRILLING 6.6): the tactic id becomes
  the file name, so an id that could escape the tactics directory
  (`../x`) is rejected — the id character set is checked before anything is
  written, and validation now happens before the target directory is
  created. The http fetch is bounded: a 60 s total timeout and a 1 MiB size
  cap (an untrusted URL must not stream unboundedly into memory); the body
  must be valid UTF-8.
- **OpenAI client** (`llm/client.rs`): a 30 s connect timeout (connect phase
  only — a total `timeout()` would cut long streams off mid-generation).
  Verified against the API docs: the SSE framing (`data:` lines, `[DONE]`,
  comment frames) and the index-keyed tool-call delta accumulation match the
  chat-completions streaming format.
- **De-duplication**: the `<config>/automaton` directory construction
  (catalog + mcp config) is one helper (`config::automaton_config_dir`); the
  `mcp__` tool-name prefix is one constant (`mcp::TOOL_PREFIX`) used by both
  the name builder and the dispatch match.
- e2e: the mock MCP server now sends a server-initiated request at
  `initialize` and dies if the client does not reply (strict regression
  check for the -32601 handling); scenario E covers the journaled transport
  failure (a server that exits after `tools/list`).

## Stage 7 implementation — CLOSED (2026-12-13)

Streaming markdown rendering for the assistant dialogue (the user's report:
"the output of automaton lacks markdown renderer"). Three options were
weighed — render-on-completion via termimad, an incremental streaming
renderer, and a full TUI — and the user accepted the incremental renderer.

### 7.1 Architecture — DECISION ACCEPTED (2026-12-13, user)

An incremental streaming renderer (`src/markdown.rs`): **pulldown-cmark**
(pull parser; events carry byte ranges via `into_offset_iter`) drives a small
ANSI renderer. Everything before the start of the **last block-level event**
is a stable prefix — emitted once, append-only (scroll-safe); the unstable
tail (the currently open block: paragraph being extended, fence not yet
closed, list still growing) is re-rendered on every delta and redrawn with
cursor-up + clear-to-end-of-screen. The stable-prefix rule is sound because
any retroactive change (setext promotion, lazy continuation, fence closure)
either moves the last block start earlier or lives inside the tail.

Implementation note (2026-12-13): the shipped protocol is a **line-diff**
between consecutive renders rather than the block-boundary scheme sketched
above. Each delta re-renders the whole (small) message, then diffs the new
lines against the lines currently on screen: the unchanged prefix stays put,
and from the first differing row onward the cursor moves up
(`ESC[{n}A`), clears to end of screen (`ESC[J`), and the new tail is rewritten.
This is strictly more robust than the block-boundary rule — it also handles
`tail_start` moving *forward* (e.g. `a` → `a\n\nb`), setext promotion, and a
tail that *shrinks* (stale rows are erased, no scroll-back spam) — and it keeps
the stable-prefix guarantee intact (the prefix is never rewritten). The
decision above stands; only the redraw mechanism is refined here.

### 7.2 Styling scope — DECISION ACCEPTED

Headings bold + accent, emphasis bold/italic, inline code, links underlined,
lists with bullets + indent, blockquotes dimmed, rules dimmed. **Code blocks
render plain — syntax highlighting is deferred** (syntect is a heavy
dependency; revisit if it proves needed). **GFM tables are deferred**
(pulldown-cmark core limitation) — they render as plain text for now.

Correction note (2026-12-13, stage 8): both deferrals are superseded — see
§8. The "core limitation" claim was wrong: `Options::ENABLE_TABLES` (0.13.6)
emits `Tag::Table(AlignmentIndex)` plus head/row/cell events; the renderer
simply had the option off. And syntect proved needed: fenced code blocks are
now syntax-highlighted through a bundled 16-color-safe theme.

### 7.3 Line handling — DECISION ACCEPTED

Soft breaks are preserved as line breaks (the model's line structure is
kept — no paragraph reflow); long lines are word-wrapped at the terminal
width. Invariant: **no emitted line ever exceeds the width**, so the
cursor/line counting for the tail redraw stays correct even with wrapped
content.

### 7.4 Gating — DECISION ACCEPTED

Rendering is active only when stdout is a terminal (piped output and files
stay plain — the e2e suite and `automaton > log.txt` are unaffected);
`--no-markdown` opts out per session; `NO_COLOR` in the environment falls
back to plain text.

### 7.5 Full TUI — REJECTED (for now)

A ratatui/termimad full-screen interface would rework the line-based
dialogue loop and the inline prompts (safety check, escalation, analyst
confirmation) and conflicts with the "text interface" positioning
(DESIGN.md §1). Revisit only if a scrolling interface is ever wanted.

## Stage 8 implementation — CLOSED (2026-12-13)

The two markdown extras deferred in 7.2 (PLAN.md stage 8, user-accepted):
GFM tables and syntax highlighting for fenced code blocks. Both land
through the existing segs/wrap/serialize pipeline and the stage-7 streaming
protocol; the width invariant (7.3) and the gating (7.4) are untouched.

### 8.1 Table overflow — DECISION ACCEPTED (2026-12-13, user)

A cell wider than its column wraps inside the cell (word-wrap, long tokens
hard-split); a row whose cells wrap becomes several physical lines, the
remaining cells padded on the following lines. Column width = max display
width of cell content (CJK-safe), 1-space padding per side; alignment from
the table's per-column `AlignmentIndex`; borders dim, header bold.

### 8.2 Plain-mode tables — DECISION ACCEPTED (2026-12-13, user)

The plain (`styled = false`) render uses the same `│`/`─` box layout,
escape-free — so piped output for a message containing tables changes from
raw pipe text to the plain box. This is the only intentional change to
piped bytes; everything else stays byte-identical.

### 8.3 Color support — DECISION ACCEPTED (2026-12-13, user)

COLORTERM-gated, decided once per session: `COLORTERM=truecolor|24bit` →
24-bit `\e[38;2;r;g;mb`; otherwise a deterministic nearest-color
quantization onto the xterm 16-color palette (SGR 30–37/90–97, ties to the
lower index); otherwise plain. No terminal-query sequences. Highlighting is
strictly under `styled` — the 7.4 gating is untouched.

### 8.4 Theme — DECISION ACCEPTED (2026-12-13, user)

A custom theme bundled in the source, tuned so every color is an exact
xterm-16 entry (quantization is lossless); not a shipped base16 set. The
"no rule matched" foreground is a sentinel that maps to the terminal's
default color (light-background terminals keep their text color). Operators
stay default; type names (`entity.name.struct/enum/class`) get the type
color.

### 8.5 Highlighter — DECISION ACCEPTED (2026-12-13, user)

syntect 5.3.0, `default-features = false`, features `default-syntaxes` +
`regex-fancy` (pure Rust — no onig C toolchain; `default-themes` dropped,
the custom theme of 8.4 is used instead). Language resolution: fence info
string → `find_syntax_by_token`/`find_syntax_by_extension` (aliases
`rs`/`sh`/`py` …; `main.rs` → `rs`; comma attributes like `rust,ignore`
cut to the language token); unknown or empty → plain. Lines are fed to
`HighlightLines` with their trailing newline — a `#`-comment's pop rule
needs it, else the comment context leaks into following lines
(regression-tested).
