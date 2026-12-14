# automaton

A text-interface harness for managing LLM-driven code writing, written in
Rust. Automaton drives the dialogue with the LLM over the OpenAI API itself,
provides the LLM with tools (read/edit files, run commands), and keeps the
work inside an explicit finite state machine instead of letting the model
freestyle.

## Idea

The program manages the process of writing code with an LLM. A finite state
machine is built from accompanying files: **states are tasks**, **transitions
are LLM actions**, and **gates** on transitions check whether the transition
is allowed.

- **Tactic** — states, gates and transitions described in a single TOML
  file. Users create tactics or download them from a repository; the main
  general-purpose tactics ship with the program.
- **Strategy** — a set of tactics (e.g. "develop a web service in Java",
  "fix a bug"). Additional tactics can be attached on the fly: a separate
  analyst subagent inspects the repository and picks them while the task
  runs.
- **Gates** — each gate is checked by a subagent: a copy of the session with
  a compressed context (the same summarization the opencode agent performs).
  The subagent returns a verdict plus a route: allow, deny with a correction
  back to the LLM, or deny with escalation to the user.
- **Mandatory MCP calls** — a tactic can require a specific MCP tool call;
  if the LLM did the work on its own instead, the gate does not open.

## Goals

- Higher code quality and less code volume.
- Right tools and approaches for writing code.
- An interview with the user at decision forks.
- Even the dumbest LLM should be amplified by this program.

## Configuration

### Config file

LLM connection settings can live in a config file:
`$XDG_CONFIG_HOME/automaton/config.toml` (`~/.config/automaton/config.toml`
when `XDG_CONFIG_HOME` is unset — the same directory as the user tactics and
the user-level `mcp.toml`):

```toml
[llm]
# Any OpenAI-compatible endpoint.          Default: https://api.openai.com/v1
base_url    = "http://169.254.160.204:47832/v1"
# Model for the main dialogue.             Default: gpt-4o
model       = "qwen4-35b-a3b-ud-q4_k_xl"
# Optional: the NAME of the env var the API key is read from (not the key
# itself). Omit it entirely for keyless local servers.
api_key_env = "MY_PROJECT_API_KEY"
```

Every key is optional, and so is the `[llm]` section itself. Empty values
are rejected as typos (express "unset" by omitting the key); a malformed
file is a startup error; a missing file is fine; unknown keys are ignored.

### Priority

CLI arguments > environment variables > config file > built-in defaults:

| Setting  | CLI flag     | Env var             | Config key      | Default                   |
|----------|--------------|---------------------|-----------------|---------------------------|
| Base URL | `--base-url` | `AUTOMATON_BASE_URL`| `llm.base_url`  | `https://api.openai.com/v1` |
| Model    | `--model`    | `AUTOMATON_MODEL`   | `llm.model`     | `gpt-4o`                  |

The per-role models (safety, gate, summary, analyst) have env vars and CLI
flags only and default to the main model.

### API key

The key is resolved as: `AUTOMATON_API_KEY` > the variable named by
`api_key_env` > `OPENAI_API_KEY`; the first non-empty value wins — a
set-but-empty variable counts as unset at every layer.

The key is **optional**: with no key anywhere, automaton runs
unauthenticated (it sends no `Authorization` header at all) and prints a
note at startup — for local LLM servers that need none. Against a
protected endpoint the server's own `401` surfaces the missing key.

## Status

Stage 0 (design) is complete: all decisions are recorded in
[`docs/GRILLING.md`](docs/GRILLING.md), consolidated in
[`docs/DESIGN.md`](docs/DESIGN.md); the tactic file format is specified in
[`docs/TACTIC_FORMAT.md`](docs/TACTIC_FORMAT.md); the vision and MVP scope in
[`docs/MAIN.md`](docs/MAIN.md).

Stage 1 (harness skeleton) is implemented: CLI dialogue loop with streaming
and an OpenAI-compatible client (chat completions + tool calls). Stage 2 is
implemented: LLM tools (read file, write file, run command) with the command
safety check subagent — safe commands run automatically, suspicious ones are
confirmed by the user with the subagent's descriptions. Stage 3 is
implemented: TOML tactic loader with structural validation, FSM core
(`state_done` transitions, built-in DONE/ABORTED terminals) and the session
journal. Stage 4 is implemented: transition gates (command / llm / mcp) with
verdict + deny routes, the 3-attempt safety net, escalation modes,
`/gate override`, and lazy session compaction. Stage 5 is implemented: the
analyst subagent (tactic selection from the catalog, work-report checking),
strategy manifests, the built-in `fix_bug` tactic, and the user tactics
directory. Stage 6 is implemented: the MCP client (stdio servers from
`mcp.toml`) with mandatory MCP gates cross-checked against the session
journal, sudo commands on Linux/macOS (sudo itself prompts for the password),
and `automaton install` for tactics from a URL or file. Stage 7 is implemented:
the assistant dialogue gets a live markdown renderer — incremental streaming
rendering with pulldown-cmark and ANSI styling on a terminal, with plain-text
fallbacks for piped output, `--no-markdown`, and `NO_COLOR`. Stage 8 is
implemented: the renderer gains GFM tables (box layout with alignment and
in-cell wrapping) and syntax highlighting for fenced code blocks (syntect
with a bundled 16-color-safe theme; COLORTERM-gated truecolor with a
deterministic 16-color fallback). Post-stage: the LLM connection settings
can also live in a config file (`<config>/automaton/config.toml`), the
lowest-priority configuration layer (see Configuration above). The
implementation plan and stage progress
are tracked in [`PLAN.md`](PLAN.md).

## Platforms

Linux, Windows, macOS. Distribution: a statically linked binary.

## License

TBD.