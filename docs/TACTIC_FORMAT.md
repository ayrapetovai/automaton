# Automaton tactic file format

Status: schema agreed (stage 0, sub-step of GRILLING.md step 1; all 6
questions resolved on 2026-12-13). Basis: MAIN.md + decisions of GRILLING.md
steps 2–4. Open tails are marked "decide at the code stage" (section 4).

A tactic is a single `.toml` file. A strategy is a directory of tactics
(+ a manifest, see the end).

## 1. Full file structure

```toml
# --- Tactic header ------------------------------------------------------
[tactic]
id          = "fix_bug"          # unique id (latin, snake_case)
version     = 1                  # schema/tactic version for compatibility
title       = "Fix a bug"
description = "Reproduce the bug, fix it, verify it, report."
applies_when = "There is a bug report or a reproducible failure; the code must be fixed."
                                # ↑ text for the analyst's catalog: when the
                                #   tactic applies. The analyst chooses by these fields.
entry       = "reproduce"        # entry state

# --- Input parameters (filled in by the analyst or the user) ------------
[inputs.bug_report]
type        = "string"           # string | path | number | bool
required    = true
description = "Bug report text or reproduction steps."

[inputs.repo_root]
type        = "path"
required    = true

# An input may carry a `default` instead of being required: activation
# seeds it into the resolved inputs, so gates resolve `{inputs.*}` without
# the user passing --input (an explicit --input value, or the analyst's
# parameter, always wins over the default).
[inputs.test_command]
type        = "string"
default     = "python3 test_stats.py"
description = "Command that runs the test suite."

# --- States ---------------------------------------------------------------
[[state]]
id     = "reproduce"
title  = "Reproduce the bug"
kind   = "task"                  # task | user | terminal
goal   = """
Find and run a scenario that reproduces the bug.
Capture the output showing the failure.
"""
# kind = "task"     — the work is done by the LLM with tools;
# kind = "user"     — state waiting for the user's answer (ask_user);
# kind = "terminal" — final: DONE and ABORTED are built-in, no need to
#                     describe them, but one can declare a custom terminal
#                     state with a title.

[[state]]
id    = "fix"
title = "Fix the code"
kind  = "task"
goal  = "Fix the root cause of the bug with a minimal change."

# --- Transitions and gates -------------------------------------------------
# Transition trigger (decision on question 1, option A): an explicit LLM
# call — the tool `state_done(state_id, report)`. The report argument is
# mandatory (see section 1a). All gates of the transition must open — then
# the transition is performed; otherwise the LLM gets a correction
# (decisions 3.1–3.2 GRILLING).
# There are NO glob restrictions on edits per state (decision on question 2):
# discipline is provided by the report + the analyst subagent's check.

[[transition]]
from = "reproduce"
to   = "report"

  # Gate 1: check by command. Success = exit code 0.
  [[transition.gate]]
  type    = "command"
  name    = "repro_exists"
  command = "cargo run --example repro 2>&1 | tee repro.log"
  cwd     = "{inputs.repo_root}"
  timeout_sec = 120

  # Gate 2: gate subagent verdict.
  # The subagent receives the checkpoint (summary + recent-context,
  # GRILLING step 2) and returns verdict + route (decision 3.1 GRILLING).
  [[transition.gate]]
  type   = "llm"
  name   = "repro_sensible"
  check  = """
  Is it true that the attached scenario really reproduces the described
  bug, and that the output in repro.log shows exactly it, not a neighboring
  error?
  """

[[transition]]
from  = "report"
to    = "fix"

[[transition]]
from  = "fix"
to    = "verify"

  # Mandatory MCP call (MAIN.md): if the LLM did the work on its own and
  # did not call the required MCP — the gate does not open.
  [[transition.gate]]
  type     = "mcp"
  name     = "mcp_used"
  server   = "semantic-memory"
  tool     = "code_search"
  required = true

[[transition]]
from = "verify"
to   = "done"

  [[transition.gate]]
  type    = "command"
  name    = "tests_pass"
  command = "cargo test"
  timeout_sec = 600

  # Analyst-confirmed work: the analyst (read_file) opens every file the
  # LLM wrote in the current state — the journal's work record, no
  # repository search, no shell — and verifies the criterion against the
  # actual file contents. A denial carries the unmet list as correction.
  [[transition.gate]]
  type  = "check"
  name  = "every_line_commented"
  check = """
  Every non-blank line of code in every file the LLM wrote in this state
  carries, on that same line, a single-line comment in the language's own
  syntax. On any uncommented line, deny with the file:line list.
  """

# --- Gate semantics ---------------------------------------------------------
# - Several gates on a transition = AND: the transition opens when ALL
#   gates have opened. The failure of any one — the transition is not
#   performed.
# - The command gate is executed by the harness itself: rc == 0 → open;
#   otherwise closed, the output goes to the LLM. Parameters (decision on
#   question 3): cwd (may reference {inputs.*}), timeout_sec (default 300
#   if not specified), env (optional). The output is captured and clipped to
#   a fixed limit; the success rule is the single one — rc == 0.
# - llm gate: gate subagent, verdict + route (allow / deny→retry_llm /
#   deny→ask_user), behavior on deny and the 3-attempt limit — decisions
#   3.1–3.3 GRILLING.md, not duplicated in the tactic schema.
# - mcp gate with required = true: the harness cross-checks the session
#   journal — was the given MCP tool called in the current state; if not →
#   the gate is closed.
# - check gate: the analyst subagent verifies the criterion against the
#   actual files the LLM wrote in the current state (the journal's work
#   record — no repository search, no shell); a denial carries the
#   analyst's unmet list as the correction.
```

## 1a. Work report (decision on question 2)

There are NO state glob restrictions in the schema. Instead — a mandatory
report:

- Leaving a state is performed by the call `state_done(state_id, report)`,
  where `report` is the model's report about the work done (what was done,
  which files were changed, what confirms it).
- The report is checked by the **analyst subagent**: it cross-checks the
  report's claims against the actual project files and the transition's gate
  conditions.
- A discrepancy between the report and reality — the gate does not open; the
  correction goes to the LLM (deny routes — decisions 3.1–3.3 GRILLING).

The point: phase discipline is held not by globs but by the mandatory report
and its external check — the model cannot claim "done" for something that did
not happen.

## 2. What the schema does NOT describe (lives in the runtime, GRILLING decisions)

- Summarization and checkpoints (step 2), deny routes and attempt limits
  (3.1–3.2), escalation modes and override (3.3), journal (3.4) — the same
  for all tactics.
- The flow of tactics and the analyst (step 4) — a separate level
  (strategy/session).

## 3. Strategy (tactic catalog) — draft manifest

```toml
# strategy.toml in the strategy directory root
[strategy]
id          = "bugfix"
title       = "Bug fix — full cycle"
description = "Reproduction, report, search, fix, verification, push."

# tactics the analyst can build the flow from:
tactics = ["fix_bug", "write_tests", "push_git"]

# tactics the analyst can add on the fly (MAIN.md: "Redis optimization")
optional_tactics = ["redis_optimization", "unit_tests_debug"]
```

## 4. Tactic storage

- Built-in: shipped with the binary (compiled in or in the installation
  directory — decide at the code stage).
- User-made: a user directory (path — decide).
- From a repository: downloading tactics/strategies (MAIN.md) — outside MVP.

## 5. Draft open questions

4. **Built-in terminal names** — DECISION ACCEPTED (2026-12-13): DONE /
   ABORTED fixed.
5. **`applies_when`** — DECISION ACCEPTED (2026-12-13): free text, no
   structure (no tags/languages introduced).
6. **Versioning** — DECISION ACCEPTED (2026-12-13): `version` in the tactic
   header is enough.

1. **Transition trigger** — DECISION ACCEPTED (2026-12-13): option A — an
   explicit LLM call (`state_done(state_id, report)`) + transition gates. No
   declarative condition language is introduced; "conditional" is expressed
   by gates (command covers the "file exists / command succeeded" scenarios).
2. **`states.constraints`** — DECISION ACCEPTED (2026-12-13): there are NO
   glob restrictions per state. Instead — a mandatory work report when
   leaving a state; the report is checked by the analyst subagent against
   the project files and gate conditions (section 1a).
3. **Command gate parameters** — DECISION ACCEPTED (2026-12-13): cwd (with
   references to `{inputs.*}`), timeout_sec (default 300), env (optional);
   output is clipped to a fixed limit; success — the single rule rc == 0;
   command retries are not introduced (that is the deny-attempt mechanics,
   3.2).