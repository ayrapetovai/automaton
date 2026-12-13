# Overview

The purpose of this document is to fix the set of features of the program being
developed.

The interface is text-based. The language is Rust. Supported platforms: Linux,
Windows, macOS. Distribution is a statically linked binary.

The automaton program is designed to manage the process of writing code with
the help of LLMs. With the accompanying files and scripts a finite state
machine is created, where states are tasks and transitions are LLM actions.
A transition can have several gates that check whether the transition is
allowed.

The program connects to the LLM via the OpenAI API.

Several states, gates and transitions together are called a "tactic".
Tactics are described in files. The user can create tactics or download them
from a repository (a distribution channel). The main general-purpose tactics
are shipped together with the automaton program.

A set of tactics is called a strategy. For example, developing a web service
in Java is a strategy. Fixing a bug can also be a strategy containing many
tactics: reproduction, reproduction report, bug search, fix, reproduction
with the fix (with debugging), fix report, Jira tracking and git push.
Additional tactics can be attached to a strategy. They are chosen on the fly,
while the task is being executed, by a separate subagent analyzing the task.
For example, optimizing Redis usage in a web service. And, for example,
writing and debugging unit tests.

Automaton can ask for the sudo password, and it launches a subagent to
determine the safety and meaningfulness of a command.

Automaton launches a subagent with a compressed fork of the session for each
gate, to check that the code matches. The subagent must grant permission;
only then does the gate open.

To carry out the user's task, automaton chooses strategies and tactics and
joins them into a work flow — a finite state machine.

Then automaton makes calls to the LLM so that it walks through the work flow.

Automaton provides the user (a human) with a window for a dialogue with the
LLM. Each user request is parsed in a separate subagent with a fork of the
session. This subagent must determine whether it is a question or a command,
fix grammatical errors, and if links and file paths are given — check that
the links open and the files exist, plus access rights and authorization for
the links. The subagent's output is the corrected request, and a flag saying
whether files must be changed or the question can simply be answered.

To change files, run commands and follow links, the LLM uses automaton's
tools, on the same principle as in opencode.

Automaton supports MCP; an MCP call can be built into tactics and made
mandatory. Automaton checks whether the LLM called the required MCP or did
the work on its own — if the MCP call is mandatory, the gate does not open.

# Goals
- Higher code quality.
- Less code volume.
- Choosing the right tools and approaches to writing code.
- Conducting an interview with the user at decision forks.
- Even the dumbest LLM must be amplified by this program.
- Reproducable results.

# Non-goals
- Saving tokens.
- Speeding up development.
- Security of the LLM's work on the local machine.

# Decisions (brainstorm 2026-12-13)

- Automaton is a harness: it drives the dialogue with the LLM over the OpenAI
  API itself, it provides the LLM with tools (read/edit files, run commands)
  itself, and it shows the user the dialogue window itself. It is not a
  sidecar and not a plugin on top of someone else's harness.
- The gate subagent receives a summarization of the session context (not the
  full history and not a raw diff). The summarization is the same one the
  opencode agent does.
- Tactic selection is done by the analyst subagent based on the code in the
  repository.
- The workstream project (Python prototype) is not reused and not touched.
- Command confirmation (2026-12-13): every command from the LLM is checked by
  the command safety check subagent; not suspicious commands run
  automatically, suspicious ones are escalated to the user with the subagent's
  descriptions (command + each subcommand). Replaces "commands only with user
  confirmation" in the MVP.

## MVP (fixed proposal, under discussion)

The first version of automaton:

1. CLI dialogue loop: the user types in the terminal, the LLM answers, with
   streaming.
2. OpenAI client: chat completions with tool calls (OpenAI-compatible
   endpoint, configurable base URL).
3. LLM tools: read file, write file, run command. Commands are checked by the
   command safety check subagent: not suspicious commands run without user
   confirmation; suspicious commands — the subagent produces a description of
   the command and of each subcommand, and asks the user for confirmation
   with these descriptions.
4. Tactic loader from files (format: TOML) + FSM core: states, transitions,
   validation of transition admissibility.
5. Gates on transitions: the subagent receives the context summarization and
   returns an allow/deny verdict.
6. One built-in general-purpose tactic (e.g. fix_bug).

Not in MVP: automatic strategy selector, ledger/audit. Implemented after the
MVP (stage 6, 2026-12-13): MCP client with mandatory MCP gates, sudo
(Linux/macOS only), `automaton install` for tactics from a URL or file.

## sudo on Windows (resolved 2026-12-13)

There is no native sudo on Windows. Options: work through WSL/Git Bash, or
run the process as administrator, or limit the feature to Linux/macOS.
Decision (GRILLING 6.1): **limit the feature to Linux/macOS** — on Windows a
command using sudo is refused with a clear message returned to the model (it
can adapt). On Linux/macOS a sudo command runs with stdin attached to the
terminal, so sudo itself prompts for the password — the password never
passes through automaton's code.
