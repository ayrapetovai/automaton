# PLAN — automaton MVP implementation

Status: agreed 2026-12-13; stages 1–8 DONE (2026-12-13).
Basis: `docs/MAIN.md` (MVP), `docs/DESIGN.md` (§9 MVP, §10 open tails,
§11 stages), `docs/GRILLING.md` (decision trail), `docs/TACTIC_FORMAT.md`
(tactic schema).

## Code-stage decisions (defaults adopted 2026-12-13)

The docs defer these to the code stage (DESIGN.md §10). Defaults adopted:

1. `no_escalate` on gate-limit exhaustion → **auto-pause** the session with a
   report to the user (no auto-abort).
2. Built-in tactics delivery → **compiled into the binary** (`include_str!`);
   the static binary stays self-contained.
3. User tactics directory → `~/.config/automaton/tactics/` (platform dirs via
   the `dirs` crate).
4. Compaction in MVP → **lazy only** (on demand / on gate request); background
   precompute deferred.
5. Output clipping: command-gate output 16 KB (head + tail); llm-gate
   checkpoint tail ≈ 15k tokens (per the compaction spec).
6. Command check "suspicious" criteria (baked into the subagent prompt):
   network access, deletions/overwrites outside the project, package installs,
   privilege escalation, writes to dotfiles/credentials; everything else runs
   automatically. Refined at the code stage, as decided in GRILLING.md.

Trivial implementation choices (not design decisions): async runtime `tokio`,
HTTP client `reqwest`, serialization `serde`/`serde_json`, CLI parsing `clap`,
errors `anyhow`; API key from env (`AUTOMATON_API_KEY`, fallback
`OPENAI_API_KEY`), base URL and model overridable by flags/env.

## Stage 1 — skeleton (DONE, 2026-12-13)

Result per DESIGN.md §11: "the LLM answers in the terminal".

Scope:

- Cargo binary crate (`automaton`).
- CLI dialogue loop: the user types in the terminal, the LLM answers, with
  streaming (SSE from chat completions).
- OpenAI client: chat completions with tool calls; OpenAI-compatible endpoint,
  configurable base URL (`--base-url` / `AUTOMATON_BASE_URL`), model
  (`--model` / `AUTOMATON_MODEL`), API key (env).
- In-memory message history per session with a minimal system prompt.
- Tool calls: parsed and displayed; answered with a stub tool result
  ("not implemented at this stage") so the protocol stays valid; the loop
  continues until the assistant stops calling tools. Real tools are Stage 2.
- Slash commands: `/quit`; Ctrl-D (EOF) exits.

Layout:

```
src/
  main.rs         # entry: config parse, client + session setup, run loop
  config.rs       # base URL, model, api key (flags + env)
  llm/mod.rs
  llm/client.rs   # OpenAI chat completions client, SSE streaming, accumulator
  llm/types.rs    # messages, tool calls, request/chunk shapes
  session.rs      # message history, system prompt
  ui.rs           # terminal dialogue loop
```

Acceptance criteria:

- `cargo build` and `cargo test` clean (unit tests: SSE frame parsing,
  stream accumulator incl. tool-call deltas, CLI arg defaults).
- Running the binary: prompt appears, message is sent, streaming answer is
  rendered, `/quit` exits; missing API key or unreachable endpoint → clear
  error message, no panic, loop continues.

Verified: 9 unit tests pass; smoke-tested against a mock SSE server —
streaming text, tool-call deltas assembled across fragments, stub tool
result kept the protocol valid (request #1 carried system + user +
assistant-tool-call + tool-result), `/quit` exits cleanly, connection
errors are reported without killing the loop.

## Stage 2 — tools (DONE, 2026-12-13)

LLM tools: read file, write file, run command; command safety check subagent
(MVP item 3: safe commands run automatically, suspicious ones are escalated to
the user with the subagent's per-subcommand descriptions). Stub tool results
from Stage 1 are replaced by real execution.

Implementation notes:

- Tools (`src/tools.rs`): `read_file`, `write_file`, `run_command`, sent via
  the API `tools` parameter; output clipped to 32 KB head+tail (tool-output
  analogue of decision 5); commands run through `sh -c` / `cmd /C` with
  stdin detached and a 300 s timeout (consistent with the command gate
  default, TACTIC_FORMAT.md).
- Command safety check (`src/subagent.rs`): the unified subagent mechanism
  (DESIGN.md §6) — session copy + task + mandatory JSON format
  (`suspicious`, `reason`, `description`, `subcommands[]`); on a format
  mismatch one NUDGE, then an error (the command is NOT executed).
  Criteria baked into the prompt per decision 6.
- Per-role model: `--safety-model` / `AUTOMATON_SAFETY_MODEL`, defaults to
  the main model; `Client` takes the model per call.
- Safety check failure or user refusal are returned to the model as tool
  results, so the conversation can continue.
- Verified: 25 unit tests; end-to-end against a mock server — safe
  auto-run, suspicious + approval (including the NUDGE round-trip and fenced
  JSON), suspicious + refusal, per-role models, tool results in history.

## Stage 3 — FSM core + TOML tactic loader (DONE, 2026-12-13)

TOML tactic loader per `docs/TACTIC_FORMAT.md`; FSM core: states, transitions
(trigger `state_done(state_id, report)`), gate admissibility validation;
terminals DONE/ABORTED; session journal (JSONL, `.automaton/sessions/<id>/`).

Implementation notes:

- `src/tactic.rs`: schema-faithful TOML loader + structural validation
  (unique state ids, transitions reference declared states or the built-in
  done/aborted, entry declared, no dead-end states, reserved ids, gate
  fields); built-in terminal ids normalized to canonical form.
- `src/fsm.rs`: FSM core — `state_done` trigger (correct state, exactly one
  outgoing transition; several transitions fail cleanly until stage 4
  gate-based selection), built-in DONE/ABORTED + custom terminal states,
  abort, tactic context block for the system prompt.
- `src/journal.rs`: append-only JSONL journal (GRILLING 3.4): session_start,
  state_entered, transition (with the work report), file tool events,
  session_end; journal failures are reported but never fatal.
- Activation via `--tactic <path>`; while a tactic is active the `state_done`
  tool is offered and the system prompt carries the tactic context
  (refreshed after every transition).
- Gates are parsed and validated but NOT executed — gate evaluation
  (command/llm/mcp, deny routes) is stage 4.
- Verified: 48 unit tests; end-to-end against a mock (transition recorded in
  the journal, system prompt refreshed to the new state); error path verified
  (invalid tool-argument JSON → graceful tool result, no phantom transition).

## Stage 4 — gates + compaction (DONE, 2026-12-13)

Session compaction subsystem (lazy per decision 4); gate subagents on the
checkpoint: `command` / `llm` / `mcp` gates, AND semantics; verdict + route
(`allow` / `deny → retry_llm` / `deny → ask_user`), 3-attempt safety net,
escalation modes, `/gate override`; clipping limits per decision 5.

Implementation notes:

- `src/gate.rs`: gate execution on `state_done` — command gates run by the
  harness (cwd with `{inputs.*}` resolution, `timeout_sec` default 300, env,
  rc == 0, output clipped to 16 KB); llm gates are subagent verdicts on the
  checkpoint with the route guidelines baked into the prompt (GRILLING 3.1);
  mcp gates cross-check the journal — required gates deny with a clear reason
  and escalate (MCP arrives in stage 6), non-required pass. Several candidates:
  the first whose gates all open wins; on denial the first denied pair carries
  the attempt counter.
- Routes: `resolve_route` applies the mode + the hard safety net (GRILLING
  3.2–3.3): auto = gate's route, 4th denial always ask_user; force_escalate =
  every denial to ask_user; no_escalate = retry_llm until the 4th denial,
  then auto-pause (decision 1: journal `paused`, session waits for
  `/gate override` or `/gate resume`). Attempt counters reset on real
  progress (a command ran or a file was written between denials).
- ask_user escalations are inline (like the command safety check): help /
  permit forcibly / abort; the decision is journaled (`user_decision`).
- User commands: `/gate mode auto|force_escalate|no_escalate`, `/gate
  override` (only a user command forces a transition; every override is
  journaled), `/gate resume`, `/compact` (manual compaction; requires the
  session journal).
- `--input KEY=VALUE` (repeatable) fills tactic inputs for `{inputs.*}`
  references — the user side of inputs; the analyst fills them from stage 5.
- `src/compaction.rs`: lazy port of the opencode algorithm (GRILLING step 2)
  — ceiling = window − max(15%, 16k); keep tail ~15k tokens; the whole
  history + instruction is sent as-is (prompt-cache friendly); fixed summary
  template with one NUDGE; update mode when a checkpoint exists; the
  checkpoint (`<conversation-checkpoint><summary>…</summary>
  <recent-context>…</recent-context>…`) replaces the history. Triggers:
  manual `/compact`, on a gate request (llm gates need the checkpoint), and
  the auto ceiling before a main request; background precompute and the
  overflow shrink cascade (85/70/50/35%) are deferred.
- Compaction failures are never fatal: the gate falls back to the clipped
  transcript tail (≈15k tokens, decision 5), the session continues.
- Journal events added: gate_denied (verdict route, attempt number),
  user_decision, override, mode_changed, compacted, paused.
- Verified: 73 unit tests (route matrix, attempt counters, input resolution,
  correction text, mcp gating, command gates, compaction thresholds/tail
  split/template detection); end-to-end against a mock — command-gate denial
  → correction → write_file → llm-gate denial (counter reset by progress);
  ask_user → permit → transition; no_escalate: 4 denials → pause → `/gate
  override`; lazy compaction incl. update mode (journal `compacted` events).

## Stage 5 — analyst + strategies + built-in tactic (DONE, 2026-12-13)

Analyst subagent (tactic selection, work-report checking, read-only in
project + `/tmp` writes); strategy manifest loading; built-in `fix_bug` tactic
compiled in (decision 2); user tactics directory (decision 3).

Implementation notes:

- `src/catalog.rs`: the tactic catalog — the built-in `fix_bug`
  (`include_str!`, `tactics/fix_bug.toml`), the user tactics directory
  `<config>/automaton/tactics` (`dirs` crate, XDG_CONFIG_HOME/~/.config on
  Linux), and the strategy directory. Id collisions: strategy directory >
  user directory > built-in; broken files are skipped with a warning.
- `src/strategy.rs`: `strategy.toml` manifest loader + validation (id/title
  required; `tactics` + `optional_tactics` lists; every referenced tactic
  must resolve in the catalog — a missing one is a startup error).
- `src/analyst.rs`: the analyst subagent (unified mechanism: session copy +
  task + mandatory JSON, one NUDGE). Tools: `read_file` anywhere,
  `write_file` only inside the system temp directory (checked per call,
  lexical `..` normalization, symlink-tolerant); no `run_command` in the MVP
  (GRILLING 5.5). Two roles: `select` (tactic proposal from the catalog
  listing, GRILLING 4.2) and `check_report` (work-report cross-check,
  TACTIC_FORMAT.md 1a).
- Selection flow (GRILLING 4.4): on the first user message without
  `--tactic`, the analyst proposes a tactic; the user confirms inline —
  Enter accepts, a catalog id replaces, anything else rejects. The accepted
  choice is journaled (`analyst_selected`).
- Inputs (GRILLING 5.3): the analyst's parameters become the tactic inputs;
  `--input` values win. Activation validates that every required input is
  filled (clear error, no activation).
- Report checking is wired into `gate::evaluate`: a candidate whose declared
  gates all open is then checked by the analyst; a discrepancy — or a failed
  check — closes the transition (fail closed), journaled as `gate_denied`
  with gate `report_check` and the discrepancy list (GRILLING 5.4).
- `--analyst-model` / `AUTOMATON_ANALYST_MODEL` (defaults to the main model);
  `--strategy <dir>` / `AUTOMATON_STRATEGY`.
- Verified: 91 unit tests (catalog assembly/collisions/manifest validation,
  analyst path sandbox + JSON formats, report-situation text); end-to-end
  against a mock — analyst select → accept → activation → gate → report
  check → transition; replace with missing inputs → clean validation error;
  reject → session continues tactic-free; report discrepancy → `report_check`
  denial + correction.

## Stage 6 — fullness (DONE, 2026-12-13)

MCP client + mandatory MCP gates, sudo (Linux/macOS only), `automaton
install` for tactic download; the ledger/audit beyond the journal is deferred
by explicit user decision (GRILLING 6.7).

Implementation notes:

- `src/mcp.rs`: MCP client (stdio transport, JSON-RPC 2.0 newline-delimited,
  MCP spec 2025-06-18). Servers are configured in `mcp.toml` — user level
  `<config>/automaton/mcp.toml` plus project level `.automaton/mcp.toml`; on
  a name collision the project entry wins (GRILLING 6.2). All servers start
  at session start; a server that fails to start or hangs is reported and
  skipped — never fatal; a JSON-RPC call has a 30 s timeout; the handshake is
  `initialize` → `notifications/initialized` → `tools/list` (pagination via
  `nextCursor`); servers are killed at session end (GRILLING 6.3). Tools are
  offered to the LLM as `mcp__<server>__<tool>`, sanitized to
  `[A-Za-z0-9_-]` and truncated to the 64-character limit (GRILLING 6.4).
- Mandatory MCP gates (GRILLING 6.5): a required `mcp` gate opens only if a
  successful call to `server.tool` is recorded in the session journal in the
  current state (`tool_mcp` events after the last `state_entered`;
  TACTIC_FORMAT.md); a failed call does not count, entering a state resets
  the check. Otherwise the gate denies with the precise reason and escalates
  (ask_user route). The tactic
  prompt context names the required MCP calls of the outgoing transitions, so
  the model makes them before `state_done`; the built-in `fix_bug` tactic's
  mcp gate is now `required = true`.
- `src/install.rs` + `automaton install <url|path>` (GRILLING 6.6, 6.8): an
  http(s) URL is fetched (60 s timeout, 1 MiB cap), a local path is read;
  the content is parsed and validated as a tactic, then saved into the user
  tactics directory as `<tactic-id>.toml` (the catalog picks it up on the
  next run). An invalid tactic — or one whose id is not safe as a file name —
  is never written.
- sudo (GRILLING 6.1): limited to Linux/macOS — on Windows a command using
  sudo is refused with a clear message returned to the model. Such commands
  run with the terminal attached (stdin inherited) so sudo itself prompts for
  the password; the password never passes through automaton's code. The
  safety check subagent still gates the command first.
- `ToolFunction` name/description widened to owned `String` (MCP tool names
  and descriptions are dynamic).
- Verified: 114 unit tests (mcp config loading/collision precedence,
  tool-name sanitization, tools/list parsing, the -32601 reply to
  server-initiated requests, journal cross-check, gate behavior, sudo
  detection, install validation incl. the file-name safety check, plus
  sh-mock-server tests for pagination, collision dedup, and resolve/call);
  e2e against a mock LLM and mock MCP servers — happy path (mcp call → gate
  opens → transition), deny → help → recover, install (valid + invalid),
  broken-server resilience, journaled transport failure.
- Mutation testing: 42/42 mutations killed (the stage-6 round extended the
  harness from 22 to 42; one finding fixed — the escape-id install test is
  now hermetic under mutation, GRILLING 6.8).

## Stage 7 — streaming markdown rendering (DONE, 2026-12-13)

The assistant dialogue gets a live markdown renderer (GRILLING 7.1–7.5,
user-accepted): incremental streaming rendering with pulldown-cmark —
append-only stable prefix, cursor-managed redraw of the open tail; TTY-gated
with `--no-markdown` and `NO_COLOR` fallbacks; code highlighting and GFM
tables deferred.

Scope:

- `src/markdown.rs`: the renderer — a pure `render(text, width, styled)`
  core (events → ANSI string, unit-testable) plus the streaming driver
  (feed/finish, tail-redraw emission); a terminal simulator in the tests
  replays the emitted writes and asserts the visible result.
- `ui.rs`: the main loop's assistant text goes through the renderer instead
  of raw `print!`; everything else (tool lines, gate denials, prompts)
  stays plain.
- `config.rs`: `--no-markdown` flag.

Implementation notes:

- `src/markdown.rs`: a `Renderer` event state machine (pulldown-cmark
  `into_offset_iter`) emits styled segments; `wrap_segs`/`scan_tokens`/
  `hard_chunks` do word-wrap + hard-split so no emitted line exceeds the
  width (the cursor accounting for the tail redraw stays correct). Styled
  scope per GRILLING 7.2: headings bold+cyan, strong bold, emphasis italic,
  inline code reverse video, links underlined, images dim, blockquotes dim
  with a `│ ` bar, rules dim, ordered lists keep their start numbers; soft
  breaks are preserved as line breaks. Inline-HTML events are dropped (text
  between tags kept); fenced code blocks render plain (syntect deferred);
  GFM tables render as plain text (pulldown-cmark core limitation).
- `Stream` (feed/finish) implements the **line-diff** redraw protocol (GRILLING
  7.1 implementation note): re-render the whole message, keep the unchanged
  prefix on screen, and from the first changed row onward move up
  (`ESC[{n}A`) + clear to end of screen (`ESC[J`) + rewrite the tail. This
  handles `tail_start` moving forward, setext promotion, and a shrinking tail.
- `ui.rs`: `md_active` per `stream_chat` call — a `Stream` is created with the
  terminal width, the streaming closure feeds each delta and prints the diff
  buffer, and `finish()` runs after the stream; the trailing `println!()` is
  skipped when the renderer is active.
- Gating (GRILLING 7.4): rendering fires only when stdout is a terminal;
  `--no-markdown` and `NO_COLOR` fall back to plain text. Piped output stays
  byte-identical plain (the e2e suite asserts on stdout, so it never hits the
  renderer).
- Verified: 139 unit tests (styling scope, wrapping/hard-split, the
  stable-prefix + tail-redraw protocol via the VTerm simulator — char-by-char
  streaming equals a one-shot render, styled and plain — plus the plain
  fallbacks and the reverse-video-space artifact fix); e2e re-run all green
  (piped stdout → plain path byte-identical); a pty smoke test drives the real
  binary under a pseudo-terminal and confirms the renderer is active on a TTY
  (heading accent, bold, reverse video, underline, list bullet) and that both
  `NO_COLOR` and `--no-markdown` fall back to plain.
- Mutation testing: 51/51 mutations killed (the stage-7 round extended the
  harness from 42 to 51; one survivor — code blocks styling the plain path —
  was closed by a new "unstyled text stays escape-free when styled" test).

Acceptance criteria:

- `cargo build`/`cargo test` clean; unit tests cover the styling scope
  (7.2), soft-break preservation + wrapping (7.3), the stable-prefix/
  tail-redraw protocol (the simulator asserts the prefix is never
  corrupted), and the plain fallbacks (7.4).
- Existing e2e unchanged and green (piped stdout → plain path).

## Stage 8 — markdown extras: GFM tables + syntax highlighting (DONE, 2026-12-13)

Status: done 2026-12-13 — stages A and B implemented and verified; docs
pass (C) in the closing commit. Basis: GRILLING 7.2 (the deferred extras;
its "pulldown-cmark core limitation" claim for tables is corrected below
and in GRILLING 7.2), GRILLING 7.1/7.3/7.4 (the redraw protocol, line
handling and gating this stage did not change). The two features landed as
two stages of work (A: tables, no new dependency; B: highlighting, new
dependency) plus the docs pass (C); the five design decisions are recorded
in GRILLING §8.

Facts established before planning (2026-12-13, verified against the vendored
crates and a live parse):

- GFM tables are NOT a pulldown-cmark limitation: `Options::ENABLE_TABLES`
  (0.13.6) emits `Tag::Table(AlignmentIndex)` (per-column alignment) plus
  `TableHead`/`TableRow`/`TableCell` events. The renderer uses
  `Options::empty()`, so table source currently falls through as plain Text
  events (pipes included) — GRILLING 7.2's wording is corrected in stage C.
- syntect 5.3.0 with `default-features = false`, `features =
  ["default-syntaxes", "default-themes", "regex-fancy"]` is pure Rust (no C
  toolchain — onig/onig_sys drop out; matters for the static-binary and
  Windows goals) and embeds the 360 KB default syntax pack. API:
  `HighlightLines` (stateful across lines), `SyntaxSet::load_defaults_newlines`,
  `ThemeSet::load_defaults`.
- Renderer integration points (`src/markdown.rs`): segments are
  `(u8 style-bits, String)`; `wrap_segs` preserves per-segment style across
  hard splits; `serialize` emits SGR per segment; code blocks bypass both via
  `push_raw_line`; `Stream` is a line-diff of full re-renders; gating is
  `active()` (TTY ∧ ¬NO_COLOR ∧ ¬--no-markdown).

Design decisions (accepted by the user, 2026-12-13):

1. Table overflow → **in-cell wrapping**: a cell wider than its column wraps
   inside the cell (word-wrap, long tokens hard-split); a row whose cells
   wrap becomes several physical lines, remaining cells padded on the
   following lines.
2. Plain-mode tables → **plain box**: the same layout with `│`/`─` borders
   and no ANSI. Piped output for messages containing tables therefore changes
   from raw pipe text to the plain box.
3. Color support → **COLORTERM-gated**: `COLORTERM=truecolor|24bit` → 24-bit
   `\e[38;2;r;g;mb`; otherwise a deterministic 16-color quantization of the
   theme (SGR 30–37/90–97, staying inside the existing escape surface);
   otherwise code renders plain.
4. Theme → **custom 16-color-safe theme** bundled in the source, tuned for
   the quantization target (not a shipped base16 set).
5. Highlighter → **syntect** with the trimmed pure-Rust feature set above.

Scope:

Stage A — GFM tables (no new dependency):

- `Options::ENABLE_TABLES` (tables only — not `ENABLE_GFM`, whose only extra
  is `[!NOTE]`-style blockquote tags); a `TableCtx` on the Renderer
  (alignments, rows of cells); cells collect their inline content through the
  existing `segs` mechanism, so inline code/emphasis inside cells keep working.
- Box rendering: column width = max display width of cell content
  (`disp_width`, CJK-safe) with 1-space padding per side; alignment from
  `Tag::Table(AlignmentIndex)` (left/right/center padding); borders dim
  (reuse `DIM`), header bold.
- In-cell wrapping (decision 1): cell content wraps at its column width
  through the existing `wrap_segs`/`hard_chunks` machinery; multi-line rows
  align their physical lines. Every column fits by construction, so the
  width invariant (7.3) holds for any table.
- Streaming: a half-typed table (delimiter row not yet present) parses as a
  paragraph until it completes; the flip-in goes through the existing
  line-diff redraw (the setext-promotion case). Tables are small; whole-table
  re-render per delta is cheap.
- Plain mode (`styled = false`): the same box layout without ANSI (decision
  2), escape-free.

Stage B — syntax highlighting (new dependency: syntect, trimmed features):

- `OnceLock` one-time init of `SyntaxSet::load_defaults_newlines()`; the
  custom theme (decision 4) is built in the source, so no bundled themes
  are loaded and the `default-themes` feature is dropped (final features:
  `default-syntaxes`, `regex-fancy`).
- Language resolution: fence info string (`Tag::CodeBlock(CodeBlockKind::
  Fenced(info))`) → `find_syntax_by_token`/`find_syntax_by_extension`
  (aliases `rs`/`sh`/`py` …; `main.rs` → `rs`); unknown or empty → no
  highlighter (today's plain rendering).
- syntect's line-based parsing needs each line fed **with** its trailing
  newline (a `#`-comment's pop rule needs it), else the comment context
  leaks into the following lines — the renderer appends `\n` and strips
  it from the regions again.
- Segment model grows a color: `segs: Vec<(u8, String)>` →
  `Seg { bits, fg: Option<Rgb>, text }`; `serialize` appends the fg SGR;
  `wrap_segs` carries it across hard splits (it already carries per-segment
  style).
- Code blocks route through the normal segs/wrap/serialize pipeline when
  highlighting is active; when it is off (plain path, no color support) the
  existing `push_raw_line` path stays byte-identical.
- Color mode decided once per session from `COLORTERM` (decision 3);
  highlighting strictly under `styled` — GRILLING 7.4 gating untouched; the
  "unstyled text stays escape-free" mutation test stays green.
- No highlight cache in v1: syntect highlights ~10k+ lines/sec, so
  whole-block re-highlight per delta is fine for realistic blocks, and
  `HighlightLines` is stateful across lines (context-sensitive syntaxes need
  it — a naive complete-line cache would break mid-parse state). Revisit only
  if profiling shows a problem.

Stage C — docs: correct GRILLING 7.2 (tables option, not a core limitation),
record the five decisions, README status.

Implementation notes (2026-12-13):

- Stage A: `Options::ENABLE_TABLES` (tables only); a `TableCtx` collects the
  per-column alignments and the rows of cells; cells go through the existing
  segs mechanism, so inline code/emphasis inside cells keep working. Box
  layout: CJK-safe column widths (`disp_width`), alignment padding, dim
  borders, bold header; in-cell wrapping reuses `wrap_segs`/`hard_chunks`,
  multi-line rows pad the following physical lines; the plain path renders
  the same box without ANSI (decision 2). Streaming equivalence asserted
  through the VTerm simulator (char-by-char ≡ one-shot, styled and plain),
  including the paragraph→box flip when the delimiter row arrives and rows
  growing mid-stream.
- Stage B: syntect behind a `OnceLock` (features `default-syntaxes` +
  `regex-fancy`; `default-themes` dropped — the custom theme is built in the
  source); the segment model grows a foreground (`Seg { bits, fg, text }`);
  `ColorMode` (Plain / Sixteen / TrueColor) is fixed per session from
  `COLORTERM` (decision 3); the bundled theme's every color is an exact
  xterm-16 entry (quantization lossless, ties to the lower index) and its
  "no rule matched" sentinel maps to the terminal default (decision 4).
  Highlighted fenced blocks route through the normal segs/wrap/serialize
  pipeline; unknown languages, indented blocks and colorless output keep the
  raw `push_raw_line` path byte-identical. Lines are fed to `HighlightLines`
  with their trailing newline — without it a `#`-comment's pop rule never
  fires and the comment context leaks into following lines (regression-
  tested). Test helpers pin the color mode explicitly, so the suite is
  deterministic with or without `COLORTERM` in the environment.
- Verified: 169 unit tests (stage 8 adds 27: 14 for tables — alignment,
  CJK, empty cells, inline code in cells, in-cell wrapping, ragged rows,
  plain box, width sweep incl. the degenerate case, blockquote bar,
  streaming equivalence; 13 for highlighting — token-coloring fixtures,
  lossless quantization + ties, sentinel theme, 16-color mode, alias
  resolution incl. comma attributes, the comment-leak regression, colored
  wrapping incl. per-character SGR through the redraw protocol, escape-free
  plain/unknown/indented paths, piped hard-split layout anchor; the stage-7
  plain-code test was dropped in the post-stage review as subsumed by the
  stage-8B escape-free test); all green with and without `COLORTERM`. Pty
  smoke test: truecolor highlighting + box table on a real TTY; `NO_COLOR`
  and `--no-markdown` fall back to plain. Four more came from the
  post-stage indent-drop fix (highlighted-vs-plain indent equality, the
  narrow-width indent sweep, the all-space code line, the hard-split width
  tracker).
- Mutation testing: 76/76 mutations killed (the stage-8 round extended the
  harness from 51 to 73 — 11 table mutants, 12 highlighting mutants; the
  indent-fix round added 3 wrap mutants — keep_leading ignored, all-space
  lines kept, width tracker not reset; no survivors, no test changes needed
  beyond the suite itself).

Out of scope:

- Other pulldown-cmark extensions (`ENABLE_GFM` blockquote tags, footnotes,
  math, strikethrough, definition lists) — tables only.
- Truecolor detection beyond `COLORTERM` (no terminal-query sequences).
- Highlight caching / incremental parsing.

Acceptance criteria:

- `cargo build`/`cargo test` clean.
- Tables: alignment/width/padding unit tests (CJK, empty cells, inline code
  in cells), in-cell wrapping (multi-line rows), plain box (escape-free),
  VTerm-simulator streaming equivalence (char-by-char ≡ one-shot), styled and
  plain.
- Highlighting: per-language token-coloring fixtures, alias resolution,
  unknown language → plain, color-mode gating (COLORTERM on/off, `NO_COLOR`,
  `--no-markdown`), colored wrapping via the simulator, plain-path
  escape-free.
- Piped output: non-table, non-highlighted content byte-identical; table
  content is the plain box (decision 2).
- pty smoke test: highlighted code and a box table on a TTY; `NO_COLOR` and
  `--no-markdown` fall back to plain.
- Mutation-testing round per stage (the harness extended as in stages 6–7).
## Post-stage — config file (DONE, 2026-12-14)

A config file for the LLM connection settings:
`<config>/automaton/config.toml` (the `dirs` crate — `XDG_CONFIG_HOME`,
fallback `~/.config` on Linux; the platform config dir elsewhere — the
same directory as the user tactics and the user-level `mcp.toml`).

Decisions (user-accepted 2026-12-14):

1. Format: an `[llm]` section with exactly three parameters — `base_url`,
   `model`, `api_key_env` (the NAME of the env var the API key is read
   from, not the key itself). Room left for per-role models /
   `context_window` later; only these three are supported now.
2. Priority: CLI arguments > environment variables > config file >
   built-in defaults. `base_url`/`model` CLI fields became `Option` (the
   clap `default_value` baked in indistinguishable from "unset"); clap
   still applies the env vars; resolution layer: flag > env > file >
   default.
3. API key chain: `AUTOMATON_API_KEY` > the variable named by
   `api_key_env` > `OPENAI_API_KEY`. A named variable that is not set is
   a hard error naming it — no silent fall-through (could send the wrong
   key to the wrong endpoint).
4. Malformed `config.toml` → fail fast at startup with a clear error (the
   user wrote it on purpose); a missing file is fine; unknown keys are
   ignored (forward compatibility); empty values are rejected.
5. No `--api-key-env` CLI flag — the key NAME is stable project setup,
   config-only.

Implementation notes:

- `src/config.rs`: `ConfigFile`/`LlmConfig` serde structs (module-private —
  the only entry point is `Config::from_cli`);
  `load_config_file_from(path)` (path injectable —
  no `XDG_CONFIG_HOME` mutation in tests); pure `resolve_llm` and
  `pick_api_key` cores so the priority matrix and the key chain are
  unit-testable without touching the filesystem or the environment;
  `Config::from_cli` wires them together (the old standalone `api_key()`
  method folded in).
- Verified: 185 unit tests (13 new: parsing/partial/empty file, unknown
  keys ignored, malformed → error, empty values rejected, resolution
  priority both directions, all five API-key branches); the two existing
  default/flag tests updated for the `Option` change; clippy unchanged
  (13 pre-existing warnings). Real-binary checks: named key var unset →
  fail fast naming it; `AUTOMATON_BASE_URL` beats the config URL; the
  config URL fills the gap (observed in the request error URL); malformed
  file → startup error; no file → built-in default (reached the real
  OpenAI endpoint with the fake key → 401).

## Post-stage — mutation-testing round (rebuilt harness, 2026-12-14)

The harness (`/tmp/opencode/automaton_mutate/mutate.py`, 78 patterns) was
lost with the /tmp cleanup; rebuilt 2026-12-14 with a fresh 61-pattern set
covering every module (config weighted heaviest: 13 patterns for the
config-file layer; fsm 5, gate 10, compaction 6, tools 5, mcp 4, journal 3,
analyst 2, catalog/session/strategy/install 1 each, client 2, markdown 7).

- Round: **57/61 killed, 4 survived, 0 invalid** (136 s).
- The four survivors were genuine coverage gaps, all closed (commit
  `2ed1b21`):
  1. `cfg_default_base_url_wrong` — `defaults_are_applied` asserted against
     the `DEFAULT_*` constants themselves (tautological); now asserted
     against the literals.
  2. `gate_output_not_clipped` — no test for the 16 KB command-gate output
     clip; added (`command_gate_clips_its_output`).
  3. `compaction_tool_orphan_guard_dropped` — the existing orphan test never
     reaches the split boundary; added
     `split_tail_moves_past_a_tool_result_at_the_boundary` (the budget is
     exhausted right at a tool result).
  4. `strategy_title_check_dropped` — no rejection test for an empty-title
     manifest; added (`empty_title_is_rejected`).
- Re-run of the four mutants: **4/4 killed**. Suite: 188 unit tests green;
  clippy unchanged (13 pre-existing warnings).

## Post-stage — optional API key (keyless local servers, 2026-12-14)

Local LLM hosting services (llama.cpp, vLLM without `--api-key`, ollama)
may require no key; refusing to start without one was friction. Decisions
(user-confirmed):

1. **Always optional, no opt-in flag.** No key anywhere → automaton starts
   and runs unauthenticated, printing
   `note: no API key — requests will be unauthenticated` at startup.
   Against a protected endpoint the server's own `401` surfaces it.
2. **Empty ≡ unset, uniformly, in env vars.** `AUTOMATON_API_KEY=`, an
   empty named variable, and `OPENAI_API_KEY=` all count as "no key" and
   fall through the chain; the earlier "set-but-empty = error" hardening
   idea is retired by this. The config file keeps rejecting empty values
   (`api_key_env = ""` is a typo; "no key" in the file = omit the key).
3. **Named-but-missing variable = just no key** (no hard error): the chain
   has no error paths at all — `pick_api_key` returns `String`, not
   `Result<String>`.
4. **Header omission:** `Client::send()` adds `Authorization: Bearer …`
   only for a non-empty key — an empty key sends NO Authorization header
   (not an empty `Bearer `).

Code: `src/config.rs` (chain collapses to first non-empty of the three
sources, else `""`), `src/llm/client.rs` (conditional bearer),
`src/main.rs` (startup note). Tests: config chain rewritten (empty
skipped, no-key-anywhere = unauthenticated, precedence unchanged) + two
mock-server client tests (no `Authorization` with an empty key;
`Bearer <key>` with one). Suite: 190 green, clippy at the 13-warning
baseline.

## Post-stage — mutation round for the optional API key (2026-12-14)

Full re-round on the optional-key code: **66 patterns** — the 58-pattern
regression block (all still killed, including the four gap-closers from
the previous round) plus 8 new patterns for the optional-key change; the
3 patterns targeting the old error-path key chain were dropped as
obsolete with the rewrite.

- First pass: **65 killed / 1 survived / 0 invalid** (148 s).
- Survivor: `resolve_named_var_wiring_dropped` — a real gap: the chain
  tests only exercise the pure `pick_api_key` core, so mutating the
  named-variable lookup in `resolve_api_key` to `None` passed. Closed
  with `named_var_wiring_reads_the_config_named_variable`, which drives
  the real function through the environment (edition-2024 unsafe
  `set_var`, scoped to variables no other test reads; run 3× to rule
  out flakes) — commit `3b5a0ee`.
- Re-run of the mutant: **1/1 killed** → effectively 66/66.
- Suite: 191 unit tests green; clippy unchanged (13 pre-existing
  warnings). The startup note in `main.rs` remains intentionally
  unmutated (no test module in the bin; covered by the real-binary
  checks).

## Post-stage — redundant terminal state_done (2026-12-14)

Known gap (reported during the work, never fixed): the model kept firing
`state_done` after the FSM was already DONE/ABORTED — the tool stayed
advertised and `state_done_check` answered with an error, burning a
round-trip per stray call.

Fix (prevention over correction, commit `b7952cf`): `tool_defs` offers
`state_done` only while a tactic is loaded AND the FSM is not terminal —
in terminal states the tool simply disappears from the tool list (the
system prompt already announces the terminal state). The
`state_done_check` error stays as a backstop (paused path, future
callers). New `ui.rs` test module: two tests covering both sides
(offered mid-workflow, gone when terminal).

- Mutation round: **68/68 killed, 0 survived, 0 invalid** (148 s) —
  66-pattern regression block plus two new patterns for the fix
  (`tool_defs_terminal_check_dropped`,
  `tool_defs_offered_only_when_terminal`).
- Suite: 193 unit tests green; clippy unchanged (13 pre-existing
  warnings).

## Post-stage — external editor integration (2026-12-15)

Feature (user-confirmed decisions): while composing a message in the
dialogue input, the user presses **Ctrl+E** and the current buffer is
handed to the external text editor (`$EDITOR`); the edited content comes
back into the input line. An explicit **`/edit`** command does the same
(`/edit` opens an empty editor, `/edit <text>` prefills with the
remainder; the edited text is submitted as the message, never re-scanned
for commands).

Decisions:
1. Editor resolution: **`$EDITOR` only** — unset/empty is an error
   ("no editor configured: set $EDITOR"); no `$VISUAL` precedence, no
   fallback default. The value may contain arguments (`code --wait`) and
   runs through a shell.
2. Binding: **Ctrl+E only** (no F1/F2).
3. **Empty buffer still opens the editor** (compose from scratch).
4. `/edit` command included.
5. **Press-immediate** Ctrl+E (user's choice): the dialogue input phase
   becomes a **raw-mode line reader** (the current input is line-based
   `Lines<BufReader<Stdin>>`, which cannot observe Ctrl+E before Enter).

Design:
- `src/input.rs`: `LineEditor` — a pure byte-fed state machine (printable
  chars echo as complete UTF-8 arrives; Backspace/DEL erase one char
  CJK-width-aware; Enter submits; Ctrl+D on empty = EOF; other control
  bytes ignored; Ctrl+E yields an Edit action). `Input` — the TTY driver:
  applies raw mode for the duration of one line read (ICANON/ECHO off,
  ISIG kept so Ctrl+C still SIGINTs, VMIN=1/VTIME=0 for byte-at-a-time),
  restores canonical mode around the editor invocation, redraws the
  buffer after the editor returns (cursor-left by the old display width,
  rewrite, erase-to-EOL). Non-TTY stdin (piped input) keeps the existing
  cooked path — Ctrl+E is inert there by design.
- Windows: no raw-mode implementation — the cooked fallback stays
  (Ctrl+E inert); documented. (The platform claim is already a known
  gap; this does not regress it.)
- `src/editor.rs`: `resolve_editor()` (env, error when unset/empty);
  `edit(cmd, prefill)` — temp file + spawn (single token without shell,
  otherwise `sh -c` / `cmd /C`), wait, read back lossy, strip one
  trailing newline, always remove the temp file; `edit_command(input)`
  parses `/edit` with a word boundary (`/editx` is not the command).
- ui.rs: `/edit` dispatch next to the other commands; the composed text
  is pushed as the user message directly (no command re-scan).
- New dependency: `libc` (unix target only) for termios.

Key safety points: the terminal state is restored on every exit path
(guard with Drop); cooked gate prompts run between input phases, and
cooked reads are line-at-a-time at the kernel level, so the two readers
never interleave buffered data.

Tests: LineEditor state machine (echo/UTF-8 partials/backspace CJK/
submit/Ctrl+E/Ctrl+D/replace/ignored controls); editor (resolve error,
`cat` round-trip, trailing-newline strip, failure is an error, temp file
cleanup, `/edit` parsing incl. the boundary); a pty smoke test via
`script` with `EDITOR=cat`. Mutation patterns: editor fallback
resurrected, failure swallowed, newline not stripped, temp file leaked,
Ctrl+E ignored, EOF dropped, backspace pops a byte not a char, `/edit`
boundary dropped.

Result (commit `d6215e9`): implemented as designed — `src/input.rs`
(`LineEditor` state machine, `Input` TTY driver, `RawGuard` termios
guard), `src/editor.rs` (`resolve_editor`, `edit`/`edit_at`,
`edit_command`), ui.rs integration (raw/cooked branch, `/edit`
dispatch, `compose_in_editor`), `libc` on the unix target only.

- Suite: **209 unit tests green** (16 new: 11 LineEditor — echo/UTF-8
  partials/backspace CJK width/submit/Ctrl+E/Ctrl+D/replace/ignored
  controls; 5 editor — `/edit` parsing incl. the boundary, `$EDITOR`
  resolution, `cat` round-trip, failure is an error, temp-file cleanup
  on success AND failure via the `edit_at` seam). Clippy at the
  13-warning baseline.
- **pty smoke test** (`script -qec` with `EDITOR=cat`): the full
  press-immediate flow verified on a real TTY — raw echo, editor
  handoff with terminal restore, width-aware redraw (`ESC[5D` + text +
  `ESC[K`), submit, `/quit`.
- One bug caught during development: the temp file leaked on a spawn
  failure (removal happened after the read-back); fixed by removing it
  on every exit path.

Mutation round (2026-12-15): **78/78 killed, 0 survived, 0 invalid**
(183 s) — the 68-pattern regression block plus 10 new patterns for the
feature (`editor_fallback_resurrected`, `editor_failure_swallowed`,
`editor_newline_not_stripped`, `temp_file_not_removed`,
`edit_command_boundary_dropped`, `ctrl_e_ignored`,
`eof_on_ctrl_d_dropped`, `backspace_pops_a_byte_not_a_char`,
`replace_echoed_pointer_not_reset`, `partial_utf8_echoed_early`).
Note: the harness had to be reconstructed from the conversation record —
`/tmp/opencode` was wiped a second time (the first loss being the
pre-2026-12-14 pattern set); all 78 patterns pre-flighted clean against
the current code before the round.

## Post-stage — `check` gate: the analyst verifies the work against the written files (2026-12-15)

Background: `manual-test/comment_every_line.toml` (v2) hardcoded the
target languages twice — in the goal text (`.py`/`.c`/`.go`, `#`/`//`)
and in the command gate's `find`. Run against the automaton repo
(Rust), the model found no `.py/.c/.go` files, followed the tactic
correctly, and falsely reported "no source files". User constraints:
the tactic must be language-independent; the gate must apply to the
result of the LLM's work, not to a searched file set; no search and no
commands in gates; the gate must be present and its verifier must be
the analyst LLM; the gate type must be named `check`.

Design: a new gate type `check` — the transition declares a named
criterion; at gate execution the analyst subagent (which has
`read_file`) receives the goal, the criterion, the report, and — from
the journal — the list of files the LLM wrote in the current state; it
opens every written file and verifies the criterion against the actual
contents. No shell, no repository search. A denial is the analyst's
unmet list, routed through the existing gate machinery (retry_llm,
attempt counting, ask_user escalation); a failed check is fail closed.
The always-on report check stays: complementary — the work gate
verifies the work, the report check verifies the report.

Implementation: `Gate::Check { name, check }` (tactic.rs; validation
rejects an empty check). `Journal::current_state_writes()`
(journal.rs — `tool_file` write events since the last `state_entered`,
deduplicated, reads excluded; same scoping as the MCP gate).
gate.rs: `run_gate` gained `fsm` + `report` parameters and the `Check`
arm; `check_gate_situation` (goal + criterion + write list + report);
`describe_gate` arm; `check_denial` — factored with `report_denial`
into the shared `verdict_denial` helper. analyst.rs: `check_work()`
(open every listed file with read_file, verify the criterion; same
ReportVerdict JSON format).

Tactic `comment_every_line.toml` → v3: the command gate is gone; the
goal was rewritten (each file's own single-line comment syntax — never
"any marker counts"; the project's language is not assumed; the report
must list every commented file); the transition declares the `check`
gate `every_line_commented`.

Tests: check-gate parsing + empty-check rejection (tactic.rs);
`current_state_writes` scoping — reset on `state_entered`, reads
excluded, duplicates collapse (journal.rs); `describe_gate` Check
arm, `check_gate_situation` (all four blocks + the empty-list label),
`check_denial` (verdict carried, fallback reason) (gate.rs); the
shipped-tactics test validates the v3 file.

Review notes (2026-12-15, same day): the `repo_root` input was dropped
from the v3 tactic — with the command gate gone, nothing resolves
`{inputs.*}` and the goal text never sees input values, so the input
(and the `--input repo_root=...` promise in the docs) was dead and
misleading; the tactic works on the directory automaton was started in,
`cd` first. `manual-test/README.md` and FEATURES.md were stale (they
still described the find+awk checker) and were rewritten; the
TACTIC_FORMAT.md check-gate example now fits its fix_bug scenario.

Known limits, stated honestly: files edited via `run_command` do not
appear in the journal's work record (run_command calls are not
journaled — a pre-existing gap), so the check gate covers `write_file`
work only; the always-on report check partially covers the rest (it
reads files the report mentions). The verdict→outcome mapping inside
the run_gate Check arm is async and not unit-testable without a client
(same class as the llm-gate wiring); the denial construction is covered
by unit tests and mutation patterns.

Mutation round (2026-12-15): **88/88 killed, 0 survived, 0 invalid**
(213 s) — the 78-pattern regression block plus 10 new patterns for the
check gate (`check_gate_validation_dropped`,
`journal_writes_reset_dropped`, `journal_writes_include_reads`,
`journal_writes_dedup_dropped`, `check_gate_situation_omits_writes`,
`check_gate_situation_omits_criterion`,
`check_gate_situation_omits_goal`,
`check_gate_situation_empty_label_dropped`,
`describe_gate_check_mislabeled`, `verdict_denial_route_escalates`).

Live smoke run (2026-12-15, real endpoint, keyless): a scratch Rust
project (one `src/main.rs`, 7 non-blank lines, none commented) run with
`comment_every_line.toml` v3 — the model explored on its own, found the
`.rs` file (the case the v2 tactic got wrong), commented every line with
Rust's own `//` syntax, and called state_done. The check gate passed
first attempt (the analyst read the written file from the journal's work
record; no `gate_denied` in the journal, the transition applied). Post-
run diff: only comments added, code byte-identical; the commented file
still compiles and runs.
