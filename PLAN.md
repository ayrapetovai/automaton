# PLAN — automaton MVP implementation

Status: agreed 2026-12-13. Basis: `docs/MAIN.md` (MVP), `docs/DESIGN.md`
(§9 MVP, §10 open tails, §11 stages), `docs/GRILLING.md` (decision trail),
`docs/TACTIC_FORMAT.md` (tactic schema).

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

## Stage 4 — gates + compaction

Session compaction subsystem (lazy per decision 4); gate subagents on the
checkpoint: `command` / `llm` / `mcp` gates, AND semantics; verdict + route
(`allow` / `deny → retry_llm` / `deny → ask_user`), 3-attempt safety net,
escalation modes, `/gate override`; clipping limits per decision 5.

## Stage 5 — analyst + strategies + built-in tactic

Analyst subagent (tactic selection, work-report checking, read-only in
project + `/tmp` writes); strategy manifest loading; built-in `fix_bug` tactic
compiled in (decision 2); user tactics directory (decision 3).

## Stage 6 — fullness (post-MVP)

MCP client + mandatory MCP gates, sudo (with the Windows decision from
MAIN.md), downloading tactics from a repository, ledger/audit beyond journal.