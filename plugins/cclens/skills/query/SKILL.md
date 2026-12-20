---
name: query
description: Answer ad-hoc questions about the user's Claude Code (or other agent) usage with read-only SQL over the cclens store (cclens sql) — which files keep failing to edit, which tool errors most, usage per month, any slice the fixed views don't cover. Use when the user asks a specific question about their Claude Code sessions, another agent's rows in the multi_* tables, tool errors, or skill usage.
---

# cclens query — ad-hoc SQL over the usage store

cclens extracts every Claude Code session into a local SQLite store; any slice
its fixed views don't cover is one read-only query away. Answer the user's
question by querying the store — never by re-parsing the raw
`~/.claude/projects` transcripts yourself.

## 1. Resolve the binary

- **Binary**: prefer `cclens` if `command -v cclens` finds it. Otherwise use
  `cclens-multi claude` if `command -v cclens-multi` finds it (this fork exposes
  the same commands there). Otherwise run through Nix:
  `nix run github:lambdalisue/cclens -- <subcommand …>`. If none is available,
  stop and tell the user how to install it
  (`nix profile install github:lambdalisue/cclens`, or
  `cargo install --git https://github.com/lambdalisue/cclens`).
- Run every command below through the resolved prefix: `cclens sql …`,
  `cclens-multi claude sql …`, or
  `nix run github:lambdalisue/cclens -- sql …`.

Omit `--db` everywhere: `cclens` defaults to
`${XDG_STATE_HOME:-~/.local/state}/cclens/cclens.db`, and `cclens-multi claude`
automatically points at the shared
`${XDG_STATE_HOME:-~/.local/state}/cclens-multi/analysis.db`, so nothing is
dropped into the current project. `sql` errors on an absent store — run
`analyze` first in that case (also run it when the user wants current data; it
is incremental and fast).

## 2. Query

The query is an argument, or stdin (which sidesteps shell quoting):

```sh
cclens sql "SELECT category, tool, COUNT(*) n FROM tool_errors GROUP BY 1,2 ORDER BY n DESC"
echo "SELECT excerpt FROM tool_errors WHERE category='path-not-found'" | cclens sql
```

The store is opened read-only, so a query can never mutate it.

Schema crib — confirm with `cclens sql "SELECT sql FROM sqlite_master"` and
sample the data before relying on an encoding:

- `tool_errors` (view): one row per failed tool call —
  `session_id, project, category, excerpt, tool, target, started_epoch`.
  `category` is the failure class (`edit-precondition`, `path-not-found`,
  `blocked-by-hook`, …), `excerpt` the actual error text (carries the failing
  path), `target` the file/command when the text omits it, `project` the
  session's cwd slug. `sandbox-network` / `sandbox-write` are refusals by the
  Bash sandbox.
- `bash_commands` (view): one row per Bash run —
  `session_id, project, command, check_key, outcome, check_outcome, unsandboxed, started_epoch`.
  `command` is the leading word, `check_key` the test/build/lint check it ran
  (`cargo test`, `just check`; NULL otherwise), `outcome` `ok` or the failure
  category of the run, `check_outcome` the same for the check itself (a piped
  `| tail` can hide a failing test behind a clean exit), `unsandboxed` 1 when it ran with the sandbox disabled.
- `sessions` and `events` hold everything else (skill spans, tokens, models,
  timestamps); `surfaces` is the config catalog, where `startup_tokens` is what a
  surface costs every session and `static_tokens` its whole definition (a skill's
  body, paid only when invoked).

Other agents' rows live in the same store under `multi_*`: `multi_events` (a
view with `agent`, `project`, `kind`, `model`, `payload` JSON, …),
`multi_sessions`, `multi_observations`, `multi_inventory`, `multi_sources`.
Filter with `agent='codex'`, `'pi'`, `'opencode'`, `'devin'`, … . `payload` is
JSON text; NULL means unknown, not zero. `cclens-multi get <id> --agent <agent>`
returns one event with its source pointer.

## 3. Present

Answer the user's actual question, with the query you ran shown so it can be
tweaked. Timestamps in the store are UTC epoch — convert before presenting.
For "how is my setup doing overall", point at `/cclens:doctor` instead of
assembling it by hand.
