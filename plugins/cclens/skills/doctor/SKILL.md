---
name: doctor
description: One-screen health check of the user's Claude Code (or other agent) usage via cclens / cclens-multi — where tokens go, always-on context cost, recurring tool failures, unused config. Use when the user asks how their Claude Code setup is doing, where time or tokens are being spent or wasted, or for a cclens doctor / health check; for Codex, pi, OpenCode or Devin it points at the cclens-multi report.
---

# cclens doctor — usage health check

Run cclens over the user's Claude Code transcripts and config, then present the
one-screen health check. Everything runs locally and read-only over
`~/.claude`; nothing is sent anywhere.

## 1. Resolve the binary

- **Binary**: prefer `cclens` if `command -v cclens` finds it. Otherwise use
  `cclens-multi claude` if `command -v cclens-multi` finds it (this fork exposes
  the same commands there). Otherwise run through Nix:
  `nix run github:lambdalisue/cclens -- <subcommand …>`. If none is available,
  stop and tell the user how to install it
  (`nix profile install github:lambdalisue/cclens`, or
  `cargo install --git https://github.com/lambdalisue/cclens`).
- Run every command below through the resolved prefix: `cclens doctor`,
  `cclens-multi claude doctor`, or
  `nix run github:lambdalisue/cclens -- doctor`.

Omit `--db` everywhere: `cclens` defaults to
`${XDG_STATE_HOME:-~/.local/state}/cclens/cclens.db`, and `cclens-multi claude`
automatically points at the shared
`${XDG_STATE_HOME:-~/.local/state}/cclens-multi/analysis.db`, so nothing is
dropped into the current project.

## 2. Report

```sh
cclens doctor
```

`doctor` refreshes the store automatically (incremental; fast when current)
and prints a freshness line on stderr. If the user asked about one layer, add
`--scope global` or `--scope project:<slug>`. (`doctor` has a `--format json` for machine use, but present the default text form.)

This report only reads Claude Code data. For Codex, pi, OpenCode, Devin, OMP,
Gemini or Antigravity, run the fork's multi-agent report instead:

```sh
cclens-multi doctor --json              # every agent
cclens-multi doctor --agent codex --json # one agent
```

Present `sources` (available / unavailable) before the numbers, and keep its
caveats: NULL is unknown, not zero; failure categories and repair loops are
estimates. Add `--frozen` to read the existing store without refreshing.
`cclens-multi inventory --json` covers the configuration surfaces it can read.

## 3. Present

Relay the report's findings in the conversation language, keeping its structure
— it is split into a global section (fix in `~/.claude`) and per-project
sections (fix in each project's own config) precisely because those are
different tasks; do not merge them back together. Preserve the caveats it
prints (estimated tokens, evaluation windows); they exist so numbers are not
over-trusted. Do not pad it with generic advice.

Close by naming the follow-ups: `/cclens:optimize` to investigate and fix the
findings, `/cclens:query` for any specific slice the report does not show.
