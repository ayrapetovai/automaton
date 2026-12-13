# Automaton manual test — fix the calculator bug

A self-contained, end-to-end manual test that proves automaton **verifies** the
work it drives an LLM to do — it is not just "talking to a model".

The demo project contains a real bug. The tactic's gates refuse to advance the
state machine until the bug has actually been reproduced **and** actually
fixed, the test suite has been extended, and the extended suite has been
**mutation-tested** (deliberate defects injected into the code, each one
caught by the tests and reverted). A chatbot that merely parrots "done" would
fail this test; a run that passes it is evidence that the FSM, the gates, the
tools and the journal all do their job.

```
manual-test/
  fix_calc_bug.toml     the tactic (the harness)
  demo/
    calculator.py       contains an intentional off-by-one bug
    test_calculator.py  4 tests; 2 fail while the bug is present
  README.md             this file
```

## What this proves

| Claim                                   | How the test demonstrates it                                                            |
| --------------------------------------- | ---------------------------------------------------------------------------------------- |
| The FSM drives a task state by state    | the run moves `reproduce → fix → verify → write_tests → mutation_test → done`             |
| Gates enforce the work, not trust it    | leaving `reproduce` needs a non-empty `repro.log`; each task transition needs the suite to exit 0 |
| The bug is genuinely fixed              | the `tests_pass` gate runs the suite and only opens after the fix                        |
| Mutation testing really happened        | leaving `mutation_test` needs `mutation_report.md` with ≥3 documented mutations, and the suite green (all mutations reverted) |
| The tactic orders the work, not the user | the user prompt only states the task; the `write_tests` / `mutation_test` goals reach the model through automaton's tactic context |
| Everything is journaled                 | `.automaton/sessions/<id>/journal.jsonl` records states, transitions and tool calls      |

## The scenario

- `demo/calculator.py` — `average()` divides by `len(numbers) + 1` instead of
  `len(numbers)`, so every non-empty average is too small.
- `demo/test_calculator.py` — 4 tests; **2 fail** while the bug is present.
  The `write_tests` state extends the suite with more edge-case tests.
- The command gates in `fix_calc_bug.toml`:
  - `reproduce → fix` runs `test -s repro.log` (the model must have captured
    the failing output);
  - `verify → write_tests` and `write_tests → mutation_test` run
    `python3 test_calculator.py` and require exit 0 (the fix works; the
    extended suite is green before mutation testing starts);
  - `mutation_test → done` requires `mutation_report.md` documenting at least
    3 distinct mutations (`M1:`, `M2:`, …) **and** the suite exiting 0 — i.e.
    mutation testing was performed, recorded, and every mutation reverted.

## Prerequisites

- A Rust toolchain (to build automaton).
- Python 3 (for the demo suite).
- An OpenAI-compatible endpoint. The example below uses a local one; any
  OpenAI-compatible server works — just change the three env vars.

## Run it

**1. Build** (from the repository root):

```bash
cargo build
```

**2. Change into the demo directory.** This step matters: automaton's file and
command tools — and the gates — all resolve against the directory automaton was
started in, so it must be the project you want to work on.

```bash
cd manual-test/demo
```

**3. Point automaton at an LLM and activate the tactic:**

```bash
export AUTOMATON_API_KEY=local
export AUTOMATON_BASE_URL=http://169.254.160.204:47832/v1
export AUTOMATON_MODEL=qwen4-35b-a3b-ud-q4_k_xl

../../target/debug/automaton \
  --tactic ../fix_calc_bug.toml \
  --input repo_root="$PWD" \
  --input "test_command=python3 test_calculator.py"
```

`repo_root` must be the demo directory (that is where `repro.log` will be
checked and the tests run). `--input` values may contain spaces; they are split
on the first `=`.

**4. At the `>` prompt, state the task — and only the task**, for example:

```
Fix the calculator bug — the test suite fails.
```

Do **not** mention tests or mutation testing in the prompt. Extending the
suite and mutation testing are ordered by the tactic: automaton injects the
current state's goal into the model's system prompt after every transition
(the `write_tests` and `mutation_test` goals), so the model learns about them
from automaton, not from you. That separation is the point of the test — if
the model does work the user never asked for, the tactic context is doing its
job.

## What to observe

Watch the dialogue and note each moment:

1. **Start** — automaton activates the tactic and enters the `reproduce` state.
2. **Reproduce** — the model runs the suite (it should report the 2 failures)
   and writes `repro.log`. It then calls `state_done("reproduce", …)`.
3. **First gate** — `test -s repro.log` must pass before the transition to
   `fix` opens. (If the model skipped the log, the gate denies and it gets a
   correction — that denial is the feature working.)
4. **Fix** — the model edits `calculator.py` (removing the `+ 1`).
5. **Verify** — the model re-runs the suite; it should now pass. The
   `tests_pass` gate runs the suite itself before `verify → write_tests`
   opens.
6. **Write tests** — on automaton's order (the state goal, not the user), the
   model extends `test_calculator.py` with new edge-case tests; the gate
   requires the extended suite to pass before `mutation_test` opens.
7. **Mutation testing** — again on automaton's order, the model introduces
   deliberate mutations into `calculator.py` one at a time, runs the suite
   against each, records the results in `mutation_report.md`, and reverts
   every mutation.
8. **Final gates** — `mutation_report` (≥3 documented `M<n>:` mutations) and
   `tests_pass` (suite green — mutations reverted) must both open before
   `mutation_test → done`.
9. **Done** — the FSM reaches the built-in `done` terminal state.

On a terminal the assistant's replies are rendered as markdown (the stage-7
renderer); piped or `--no-markdown` output stays plain.

## Verify it worked

- [ ] `calculator.py` no longer has the `+ 1` bug — `grep -n "len(numbers)" calculator.py`.
- [ ] `calculator.py` carries no leftover mutation — the fix and the original
      logic are intact: `grep -nE "total \+= n|if not numbers:" calculator.py`
      still shows both lines.
- [ ] The suite passes — `python3 test_calculator.py` exits 0 — and it grew
      beyond the original 4 tests (the `write_tests` state extended it).
- [ ] `repro.log` exists and shows the original failure.
- [ ] `mutation_report.md` exists and documents at least 3 distinct mutations:
      `grep -cE 'M[0-9]+:' mutation_report.md` prints ≥ 3.
- [ ] automaton reached `done` (the session ends cleanly).

## Prove the gate really blocks (negative control)

The gates' success rules are deterministic commands. Confirm they discriminate
by hand:

**`tests_pass`** — "the suite exits 0". Run the suite **before** the fix (bug
present → exit 1, so the gate would deny a premature transition):

```bash
python3 test_calculator.py >/dev/null 2>&1; echo "bug present -> exit $?"
# apply the fix, then:
python3 test_calculator.py >/dev/null 2>&1; echo "bug fixed   -> exit $?"
```

Expected: `exit 1` then `exit 0`.

**`mutation_report`** — "≥3 documented mutations in `mutation_report.md`".
Without the report (or with fewer than 3 `M<n>:` lines) the gate command exits
non-zero, so `mutation_test → done` stays closed:

```bash
test -s mutation_report.md && [ "$(grep -cE 'M[0-9]+:' mutation_report.md)" -ge 3 ]; echo "no/few mutations -> exit $?"
# after a real mutation-testing run:
test -s mutation_report.md && [ "$(grep -cE 'M[0-9]+:' mutation_report.md)" -ge 3 ]; echo "mutations documented -> exit $?"
```

Expected: `exit 1` then `exit 0`.

## Inspect the journal

Every run is recorded under the directory automaton was started in:

```bash
ls .automaton/sessions/
cat .automaton/sessions/*/journal.jsonl | python3 -m json.tool | less
```

Look for `state_entered`, `transition` (with the work report), tool events and
the final `session_end`. This is the audit trail that the work really happened.

## If the model gets stuck

- Guide it with a plain message (e.g. "run the tests and save the output to
  repro.log first").
- `/gate mode force_escalate` to route every denial to you, or `/gate override`
  to force a transition (only a user command may override; it is journaled).
- `/abort` to stop the tactic, then start over.

## Extensions (optional)

- **Analyst selection** — drop `--tactic` and the inputs, put `fix_calc_bug.toml`
  in a strategy directory with a `strategy.toml`, and pass `--strategy <dir>`;
  the analyst will propose the tactic and fill the inputs.
- **LLM gate** — add a `[[transition.gate]]` with `type = "llm"` and a `check`
  to see the gate-subagent verdict + deny routes in action.
- **MCP gate** — add a `type = "mcp"` gate with `required = true` and configure
  a server in `mcp.toml`; the transition then needs a real MCP call in the
  journal.

## Second manual test — comment every line

`comment_every_line.toml` is a smaller, language-agnostic harness: one task
state whose only transition out is gated by

- `every_line_commented` — a checker scans every `.py` / `.c` / `.go` file
  under `repo_root` and requires a comment on each non-blank code line
  (`#` for Python, `//` for C/Go);
- `tests_pass` — the suite must still exit 0, so the model cannot pass by
  commenting code *out* instead of commenting it.

It was run against a scratch polyglot project (`/tmp/some-test-project`:
bubble sort in Python and C, a small Go web server, plus a `stats.py` /
`test_stats.py` pair providing the suite for the second gate). The tactic's
inputs carry defaults (`repo_root` = the directory automaton is started in,
`test_command` = `python3 test_stats.py`), so no `--input` is needed when
you start automaton inside the project; override them to point the tactic
at another project:

```bash
cd /tmp/some-test-project && printf 'Comment every line of code in this project.\n' | \
  AUTOMATON_API_KEY=local \
  AUTOMATON_BASE_URL=http://169.254.160.204:47832/v1 \
  AUTOMATON_MODEL=qwen4-35b-a3b-ud-q4_k_xl \
  /home/artem/code/automaton/target/debug/automaton \
  --tactic /home/artem/code/automaton/manual-test/comment_every_line.toml
```

The directory automaton starts in matters: with the default `repo_root`,
the gates and the file tools work on exactly that directory.

A passing run: the FSM enters `comment`, the model comments ~90 lines across
five files, `state_done` is checked against both gates, and it reaches
`done`. The work is verifiable after the fact — run the checker command
from the tactic (it prints `uncommented: none` and exits 0), run the suite,
and diff each file against its pre-run copy with comments stripped: only
comments were added.