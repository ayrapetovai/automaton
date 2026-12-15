# FEATURES — automaton

A feature list of the program as implemented (stages 1–8 of `PLAN.md`, plus
post-stage work). Sources: `README.md`, `docs/MAIN.md`, `docs/DESIGN.md`,
`docs/GRILLING.md`, `docs/TACTIC_FORMAT.md`, `PLAN.md`, `manual-test/README.md`,
and the code itself.

## 1. Dialogue and CLI

- Text-interface harness: the user types in the terminal, the LLM answers,
  with streaming (SSE from chat completions).
- Agentic loop: the model may call tools until it produces a plain answer;
  tool results are kept in the history and the protocol stays valid.
- Slash commands: `/quit` (alias `/exit`), `/abort`, `/compact`,
  `/edit`, `/gate mode auto|force_escalate|no_escalate`, `/gate override`,
  `/gate resume`. Ctrl-D (EOF) exits.
- External editor integration: `Ctrl+E` (raw-mode input, TTY only) hands
  the message being composed to `$EDITOR` — the edited text comes back
  into the input line. `/edit` does the same explicitly: `/edit` opens an
  empty editor, `/edit <text>` prefills, and the result is sent as the
  message. `$EDITOR` unset/empty is an error (no fallback); piped stdin
  keeps the cooked line input (Ctrl+E inert).
- Subcommand: `automaton install <url|path>` — see §8.

## 2. OpenAI-compatible client

- Chat completions with tool calls over any OpenAI-compatible endpoint.
- Config file `<config>/automaton/config.toml` (`$XDG_CONFIG_HOME` →
  `~/.config` on Linux, via the `dirs` crate — the same directory as the
  user tactics and the user-level `mcp.toml`): an `[llm]` section with
  `base_url`, `model` and `api_key_env` (the NAME of the env var the API
  key is read from). Priority: CLI arguments > environment variables >
  config file > built-in defaults. A malformed file is a startup error; a
  missing file is fine; unknown keys are ignored; empty values are
  rejected.
- Configurable base URL (`--base-url` / `AUTOMATON_BASE_URL`, default
  `https://api.openai.com/v1`), model (`--model` / `AUTOMATON_MODEL`,
  default `gpt-4o`).
- API key chain: `AUTOMATON_API_KEY` > the env var named by `api_key_env`
  > `OPENAI_API_KEY`; a set-but-empty variable counts as unset at every
  layer. The key is optional: with no key anywhere the session runs
  unauthenticated (no `Authorization` header sent at all — local LLM
  servers may require none) and a startup note says so.
- Per-role models (each defaults to the main model):
  `--safety-model` / `AUTOMATON_SAFETY_MODEL`, `--gate-model` /
  `AUTOMATON_GATE_MODEL`, `--summary-model` / `AUTOMATON_SUMMARY_MODEL`,
  `--analyst-model` / `AUTOMATON_ANALYST_MODEL`.
- Connection errors are reported without killing the dialogue loop.

## 3. LLM tools

- `read_file`, `write_file`, `run_command` — sent via the API `tools`
  parameter; tool output clipped to 32 KB head+tail; commands run through
  `sh -c` / `cmd /C` with stdin detached and a 300 s timeout.
- `state_done(state_id, report)` — offered while a tactic is active; the
  only way to leave a state (§5).
- MCP tools offered as `mcp__<server>__<tool>` (§9).
- File-tool events are journaled (`tool_file` events).

## 4. Command safety check + sudo

- Every command from the LLM is checked by a safety-check subagent (unified
  subagent mechanism: session copy + task + mandatory JSON answer, one
  NUDGE on a format mismatch).
- Criteria baked into the prompt: network access, deletions/overwrites
  outside the project, package installs, privilege escalation, writes to
  dotfiles/credentials. Everything else runs automatically.
- Suspicious commands are escalated to the user with the subagent's
  description of the command and each subcommand; refusal is returned to the
  model as a tool result so the conversation continues.
- sudo (Linux/macOS only): sudo commands run with the terminal attached so
  sudo itself prompts for the password — the password never passes through
  automaton's code. On Windows a sudo command is refused with a clear
  message returned to the model.

## 5. Tactics and the FSM core

- A tactic is a single TOML file (`docs/TACTIC_FORMAT.md`): header
  (id, version, title, description, `applies_when`, entry), typed input
  parameters, states (`task` / `user` / `terminal`), transitions, gates.
- Structural validation at load: unique state ids, transitions reference
  declared states or the built-in done/aborted, entry declared, no dead-end
  states, reserved ids, gate fields; built-in terminal ids normalized.
- FSM: states are tasks, transitions are LLM actions. Trigger — an explicit
  LLM call `state_done(state_id, report)`; the report is mandatory. Built-in
  terminals DONE/ABORTED plus custom terminal states.
- While a tactic is active the system prompt carries the tactic context
  (current state's goal, outgoing transitions' gate requirements incl.
  required MCP calls), refreshed after every transition — the model learns
  the ordered work from automaton, not from the user.
- Input parameters: typed (`string`/`path`/`number`/`bool`), `required` or
  `default`; gates reference them as `{inputs.*}`. `--input KEY=VALUE`
  (repeatable, values may contain `=`) fills them; activation seeds
  defaults and validates that every required input is filled; explicit
  `--input` / analyst values always win over defaults.
- Activation: `--tactic <path>`.

## 6. Gates

- Four gate types on a transition, AND semantics — the transition opens
  only when all gates open:
  - `command` — executed by the harness; success = rc == 0; `cwd` (with
    `{inputs.*}` resolution), `timeout_sec` (default 300), `env`; output
    captured and clipped to 16 KB head+tail.
  - `llm` — gate subagent verdict on the session checkpoint (§7) with the
    route guidelines baked into the prompt.
  - `mcp` with `required = true` — journal cross-check (§9).
  - `check` — the analyst subagent (§10) opens every file the LLM wrote in
    the current state (the journal's work record) and verifies the
    criterion against the actual file contents; no repository search, no
    shell. A denial carries the analyst's unmet list as the correction.
- Verdict + route on deny: `allow` / `deny → retry_llm` (structured
  correction to the model) / `deny → ask_user` (inline escalation: help /
  permit forcibly / abort).
- Hard safety net: 3 denied attempts in a row on one transition → the 4th
  always goes to `ask_user`; attempt counters reset on real progress (a
  command ran or a file was written between denials).
- Escalation modes per session: `auto` (default), `force_escalate` (every
  deny → ask_user), `no_escalate` (retry_llm until the 4th denial, then
  auto-pause with a report; the session waits for `/gate override` or
  `/gate resume`).
- `/gate override` — only a user command may force a transition; every
  override is journaled.
- Several candidate transitions: the first whose gates all open wins; on
  denial the first denied pair carries the attempt counter.

## 7. Compaction (lazy, opencode-style)

- Lazy only (background precompute deferred): triggers are manual
  `/compact`, a gate request (llm gates need the checkpoint), and the auto
  ceiling before a main request (ceiling = window − max(15%, 16k);
  `--context-window` / `AUTOMATON_CONTEXT_WINDOW`, default 128 000).
- Keep tail ~15k tokens verbatim; the whole history + instruction sent
  as-is (prompt-cache friendly); fixed summary template; one NUDGE on an
  unfilled template; update mode when a checkpoint exists.
- Checkpoint: `<conversation-checkpoint><summary>…</summary>
  <recent-context>…</recent-context>…</conversation-checkpoint>`; it
  replaces the history and is the artifact gate subagents receive.
- Compaction failures are never fatal: gates fall back to the clipped
  transcript tail (≈15k tokens) and the session continues.

## 8. Analyst, catalog, strategies, install

- Unified subagent mechanism (session copy + task + mandatory JSON, one
  NUDGE); sandboxed: `read_file` anywhere, `write_file` only inside the
  system temp directory (per-call check, lexical `..` normalization,
  symlink-tolerant); no `run_command`.
- Two roles:
  - `select` — on the first user message without `--tactic`, proposes a
    tactic from the catalog listing; the user confirms inline (Enter
    accepts, a catalog id replaces, anything else rejects); the accepted
    choice is journaled (`analyst_selected`). The analyst's parameters
    become the tactic inputs.
  - `check_report` — cross-checks a `state_done` work report against the
    actual project files and gate conditions; a discrepancy (or a failed
    check) closes the transition, fail closed, journaled as `gate_denied`
    with gate `report_check` and the discrepancy list.
- Tactic catalog: built-in `fix_bug` (compiled in via `include_str!`),
  user tactics directory `<config>/automaton/tactics` (platform dirs via
  the `dirs` crate), strategy directory. Id collisions: strategy > user >
  built-in; broken files are skipped with a warning.
- Strategy: `strategy.toml` manifest (id/title required; `tactics` +
  `optional_tactics` lists); every referenced tactic must resolve — a
  missing one is a startup error. `--strategy <dir>` /
  `AUTOMATON_STRATEGY`.
- `automaton install <url|path>`: http(s) URL fetched (60 s timeout, 1 MiB
  cap) or local file read; content parsed and validated as a tactic, then
  saved into the user tactics directory as `<tactic-id>.toml`; an invalid
  tactic — or one whose id is not safe as a file name — is never written.

## 9. MCP

- MCP client (stdio transport, JSON-RPC 2.0 newline-delimited, MCP spec
  2025-06-18). Servers configured in `mcp.toml`: user level
  `<config>/automaton/mcp.toml` + project level `.automaton/mcp.toml`; on
  a name collision the project entry wins.
- All servers start at session start; a server that fails to start or hangs
  is reported and skipped — never fatal; 30 s timeout per JSON-RPC call;
  handshake `initialize` → `notifications/initialized` → `tools/list`
  (pagination via `nextCursor`); servers killed at session end.
- Tools offered as `mcp__<server>__<tool>`, sanitized to `[A-Za-z0-9_-]`,
  truncated to 64 characters; first definition wins collisions.
- Mandatory MCP gates: a required `mcp` gate opens only if a successful
  call to `server.tool` is recorded in the session journal in the current
  state (`tool_mcp` events after the last `state_entered`; a failed call
  does not count; entering a state resets the check). The tactic prompt
  context names the required MCP calls of the outgoing transitions, so the
  model makes them before `state_done`; denial gives the precise reason and
  escalates (ask_user route).

## 10. Session journal

- Append-only JSONL: `.automaton/sessions/<session_id>/journal.jsonl`.
- Events: `session_start`, `state_entered`, `transition` (with the work
  report), file and MCP tool events, `gate_denied` (verdict route, attempt
  number, incl. `report_check`), `user_decision`, `override`,
  `mode_changed`, `compacted`, `paused`, `analyst_selected`,
  `session_end`.
- Position: debugging and human audit, not a security barrier (hash
  chaining deferred). Journal failures are reported but never fatal.

## 11. Markdown renderer (assistant dialogue)

- Live streaming markdown rendering on a terminal: pulldown-cmark event
  state machine, incremental — an append-only stable prefix plus a
  cursor-managed tail redraw (line-diff protocol: re-render, keep the
  unchanged prefix, move up + clear + rewrite from the first changed row).
  Char-by-char streaming equals a one-shot render (verified via a VTerm
  simulator in the tests).
- Styling: headings bold+cyan, strong bold, emphasis italic, inline code
  reverse video, links underlined, images dim, blockquotes dim with a `│`
  bar, rules dim, ordered lists keep their start numbers; soft breaks
  preserved; inline HTML dropped.
- Word-wrap + hard-split so no emitted line exceeds the terminal width
  (CJK-safe display widths); indents preserved on both styled and plain
  paths.
- GFM tables: box layout with per-column alignment, CJK-safe column
  widths, dim borders, bold header, inline code/emphasis inside cells,
  in-cell wrapping (multi-line rows pad the following lines); the plain
  path renders the same box without ANSI (escape-free).
- Syntax highlighting for fenced code blocks: syntect (trimmed pure-Rust
  feature set, no C toolchain) with a bundled custom theme whose every
  color is an exact xterm-16 entry; language resolution via fence info
  string (aliases `rs`/`sh`/`py`…); unknown/empty language → plain.
- Color support decided once per session from `COLORTERM`:
  `truecolor`/`24bit` → 24-bit SGR; otherwise deterministic 16-color
  quantization; otherwise code renders plain.
- Gating: rendering only when stdout is a terminal; `--no-markdown` and
  `NO_COLOR` fall back to plain text; piped output stays plain (tables
  become the plain box). Unstyled text stays escape-free.
- Only the assistant's text is rendered; tool lines, gate denials and
  prompts stay plain.

## 12. Bundled content

- Built-in tactic `fix_bug` (`tactics/fix_bug.toml`, compiled in):
  reproduce → report → fix → verify → done, with a command gate
  (`repro_exists`), an llm gate (`repro_sensible`), a required MCP gate and
  a test-suite gate.
- Manual-test tactics (`manual-test/`): `fix_calc_bug.toml` (end-to-end
  proof that gates enforce real work: repro log, passing suite, mutation
  report) and `comment_every_line.toml` (a `check` gate: the analyst
  verifies every line of the files the LLM wrote carries that language's
  own single-line comment; the goal reports an empty project honestly
  instead of chasing gates).

## 13. Platforms and distribution

- Linux, Windows, macOS; text interface. Distribution: a statically linked
  binary (pure-Rust dependency set — syntect trimmed to drop onig/onig_sys).

## Deferred / not implemented

- Ledger/audit beyond the per-session journal (explicitly deferred,
  GRILLING 6.7); journal hash chaining.
- Background precompute compaction and the overflow shrink cascade
  (85/70/50/35%).
- User-request parsing subagent (MAIN.md: question/command classification,
  grammar fixes, link/file checks) — designed, not implemented.
- Automatic strategy selector (MVP exclusion).
- Highlight caching / incremental parsing; truecolor detection beyond
  `COLORTERM`; other pulldown-cmark extensions (tables only).
- Rolling back file edits ("rollback" = "stay in the state and redo").