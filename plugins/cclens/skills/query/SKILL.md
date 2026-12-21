---
name: query
description: Answer ad-hoc questions about the user's Claude Code (or other agent) usage with read-only SQL over the cclens store — which files keep failing to edit, which tool errors most, usage per month, any slice the fixed views don't cover. Use when the user asks a specific question about their Claude Code sessions, another agent's rows in the multi_* tables, tool errors, or skill usage.
---

# cclens query — ad-hoc SQL over the usage store

cclens extracts every Claude Code session into a local SQLite store; any slice
its fixed views don't cover is one read-only query away. Answer the user's
question by querying the store — never by re-parsing the raw
`~/.claude/projects` transcripts yourself.

## 1. Choose the store by table name

Omit `--db` to use the default paths below.

### Any query referencing `multi_*` (including joins with Claude tables)

Use the shared `${XDG_STATE_HOME:-~/.local/state}/cclens-multi/analysis.db`
even if both CLIs are installed. Neither `cclens` nor
`nix run github:lambdalisue/cclens` targets this store by default.
If `cclens-multi` is unavailable, stop and ask the user to install it.

1. Run `cclens-multi analyze` if the store or `multi_*` tables are missing
   or the user wants current data. For `multi_*` alone, skip to step 3.
2. If the query also uses Claude tables or views (`sessions`, `events`,
   `tool_errors`), check the Claude input directory recorded by the multi analysis:
   `cclens-multi claude sql "SELECT json_extract(value, '$.claude') FROM meta WHERE key = 'multi_roots'"`.
   If Claude data is missing or needs a refresh, run `cclens-multi claude analyze`
   against the same shared store — but the two input flags are not interchangeable:

   - `--claude` (multi analyze) walks its directory recursively, so a single
     project directory works there. `--projects` (claude analyze) reads only the
     `<slug>/*.jsonl` layout one level down; JSONL files directly under it are
     skipped. Passing the same path to both is correct only when the recorded
     input is a projects-style root (the default `~/.claude/projects`). When it
     is a single project directory, pass its parent to `--projects` instead —
     sibling projects get ingested along with it, so scope the SQL to the target
     project as below. When the input has no such layout at all (a flat directory
     of transcripts), the Claude tables cannot ingest it: tell the user the mixed
     query is impossible rather than answering without those sessions.
   - Re-ingesting never deletes rows from earlier inputs: `analyze` replaces only
     the files it processes, and `projects_dir` in `meta` records just the last
     input. Compare it with the `multi_roots` input
     (`SELECT value FROM meta WHERE key = 'projects_dir'`); when they differ, or
     the store may ever have mixed inputs, do not trust whole-table counts. Scope
     every query to the target input by each row's origin —
     `WHERE source_path LIKE '<dir>/%'` on `sessions`/`events`, or
     `WHERE project = '<slug>'` on the views that join it — or analyze into a
     scratch store with `--db <path>` and query that instead.

   The two commands populate separate tables.
3. Run all SQL, including schema checks, with `cclens-multi claude sql`,
   e.g. `cclens-multi claude sql "SELECT agent, COUNT(*) FROM multi_events GROUP BY agent"`.

### Claude tables only

- **Binary**: prefer `cclens` if `command -v cclens` finds it. Otherwise use
  `cclens-multi claude` if `command -v cclens-multi` finds it (this fork exposes
  the same commands there). Otherwise run through Nix:
  `nix run github:lambdalisue/cclens -- <subcommand …>`. If none is available,
  stop and tell the user how to install it
  (`nix profile install github:lambdalisue/cclens`, or
  `cargo install --git https://github.com/lambdalisue/cclens`).
- `cclens` defaults to `${XDG_STATE_HOME:-~/.local/state}/cclens/cclens.db`;
  `cclens-multi claude` uses the shared store above. If the store is absent
  or the user wants current data, run `analyze` with the chosen prefix.
  Use the same prefix for `sql`.

## 2. Query

Replace `cclens sql` below with the SQL command from step 1. Pass the query
as an argument or via stdin to avoid shell quoting:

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

Other agents' rows live in the shared store under `multi_*`: `multi_events` (a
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
