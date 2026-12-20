---
name: optimize
description: Investigate cclens findings about the user's Claude Code usage to root cause and propose concrete config fixes — recurring tool failures, unused or heavy config, always-on context cost. Use when the user wants to optimize their Claude Code configuration, cut token waste or friction, or act on cclens doctor findings; for other agents it investigates the cclens-multi reports instead.
---

# cclens optimize — act on the findings in this session

`cclens optimize` normally launches a *new* `claude` session seeded with an
advisor prompt. This skill runs the same analysis but adopts that prompt in the
**current** session instead, so the user stays where they are.

## 1. Resolve the binary

- **Binary**: prefer `cclens` if `command -v cclens` finds it. Otherwise use
  `cclens-multi claude` if `command -v cclens-multi` finds it (this fork exposes
  the same commands there). Otherwise run through Nix:
  `nix run github:lambdalisue/cclens -- <subcommand …>`. If none is available,
  stop and tell the user how to install it
  (`nix profile install github:lambdalisue/cclens`, or
  `cargo install --git https://github.com/lambdalisue/cclens`).
- Run every command below through the resolved prefix: `cclens analyze`,
  `cclens-multi claude analyze`, or
  `nix run github:lambdalisue/cclens -- analyze`.

Omit `--db` everywhere: `cclens` defaults to
`${XDG_STATE_HOME:-~/.local/state}/cclens/cclens.db`, and `cclens-multi claude`
automatically points at the shared
`${XDG_STATE_HOME:-~/.local/state}/cclens-multi/analysis.db`, so nothing is
dropped into the current project.

## 2. Analyze and fetch the advisor prompt

```sh
cclens analyze
PROMPT="$(mktemp)"
cclens optimize --frozen --print > "$PROMPT"
```

If the user asked to optimize their global setup or one specific project, add
`--scope global` or `--scope project:<slug>` to the `optimize` command — the
prompt then pins the work to that config layer.

`--print` writes the full advisor prompt — the prescribed instructions plus the
complete findings briefing — to stdout. It goes through a temp file (`mktemp`
creates it private, `0600`), not your tool-output stream, because the briefing
carries real paths and error excerpts from the user's transcripts.

The advisor prompt is Claude-specific. For Codex, pi, OpenCode, Devin, OMP,
Gemini or Antigravity, skip it and investigate with the multi-agent reports
instead:

```sh
cclens-multi doctor --json
cclens-multi failures --agent codex --frozen --json
cclens-multi stuck    --agent codex --frozen --json
cclens-multi prompts  --agent codex --frozen --json
cclens-multi inventory --agent codex --frozen --json
```

Then propose the same kind of prioritized fixes from those findings; there is
no generated prompt for them. `cclens-multi get <id> --agent <agent>` retrieves
the source evidence behind an example.

## 3. Follow it

Read the temp file and **adopt its contents as your instructions for the rest
of the task**: investigate each finding to a root cause yourself (using
`cclens sql` against the store, and the user's actual config files), conclude
with a prioritized fix-plan naming specific file edits, and pause only for the
user's approval of that plan before editing anything.

Delete the temp file (`rm -f "$PROMPT"`) as soon as you have read it. Do not
paste the briefing wholesale back to the user — deliver the conclusions.
