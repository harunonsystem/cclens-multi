# Local multi-agent analysis

The installable binary is `cclens-multi`; the upstream library and Git history
remain intact. CLI execution never creates repositories, publishes data, or
edits agent configuration. Repository setup is separate from analysis.
`claude` forwards to the original read-only reports.

Agent adapters normalize inputs into sessions and evidence-bearing events,
including runtime-specific identity rules applied once by each adapter. The CLI
does not interpret event IDs.
Common aggregation and catalog/trace joins are pure transforms in
`multi::analysis`; they reuse upstream failure, prompt, and edit-burst classifiers.
The same private SQLite file holds both `multi_*` and original Claude tables.

Token input includes cache reads and cache writes. Those cache counters and
reasoning output are subsets, never added to totals a second time. Unknown
counters stay NULL. Report sums are sums of observed counters with coverage,
not claims of complete billing. Logged API-equivalent cost is separate from
actual payment, which is unavailable. No price table or network lookup is used.

Claude response IDs, Codex response IDs or legacy cumulative boundaries,
OpenCode message/part IDs, and pi entry IDs plus timestamps identify events.
Short pi IDs alone do not identify independent sessions. Copied fork histories are deduplicated
across an agent, not just within a file. Codex cumulative baselines in fork
prefixes do not represent new usage. Sources are replaced transactionally on
refresh; unchanged files may be skipped only under the same adapter version.
JSONL and ATIF JSON change detection hashes bytes with bounded buffering rather than retaining
the whole file; changed files are then read and their content fingerprint is
recomputed before replacement. OpenCode hashes the raw session/message/part rows
inside the same read transaction used for extraction, before parsing JSON or
classifying events. Neither check relies on file size or modification time, so
same-size rewrites and committed WAL changes remain visible.
Malformed lines, missing counters, inaccessible sources and unrecognized
records are reported as coverage gaps. A missing source is not zero usage.
A streamed Claude response keeps its known model and first available timestamp
when another block omits either field. Pi and OMP report empty usage objects
as unavailable and only count reads of a file named exactly `SKILL.md` with
a parent skill directory. Claude bookkeeping records that carry no usage, intent or tool outcome (tool
progress, subagent start/result, summaries, titles, API request shapes and
blobs) are recognized and skipped,
not counted as unknown (see the known-type list in `src/adapter/claude.rs`).

Codex response usage takes precedence from the earliest usable response
timestamp in the rollout's own thread. Child responses and records without a
response ID or usable counters do not suppress the parent's cumulative usage.
When timestamps are missing, file order determines the boundary. Undated
cumulative records use the session ID and cumulative snapshot sequence to
distinguish unrelated sessions and repeated values after a reset. Fork baseline
snapshots that carry no interval are stored only as baseline evidence. A
consecutive fork prefix verified against the parent's ordered snapshots,
including the baseline and timestamped records, uses the parent's identity; new
fork intervals keep the child's identity. Copies are aligned by per-source
record order rather than raw line numbers. Copies retaining that
identity still count once. Rows stored before sequence-aware identities are
reconciled by session, evidence order and boundary only when the cumulative
boundary is unique in both retained sequences and the immediately surrounding
evidence agrees. Repeated or overwritten undated boundaries are ambiguous, so
those rows keep their legacy identity even when that leaves copied history
counted separately. Matching usage records compare their token intervals as well
as their cumulative boundary. A legacy counter reset may keep its older
saturated delta only when the surrounding ordered boundaries prove the same
record; refreshed rows then supply the corrected delta. A legacy fork parent
whose baseline was not stored may be aligned by the following verified
consecutive records. Missing-source history is not dropped. An older
cumulative prefix is retained with estimated identity. Counter resets without
a total are detected from decreasing input or output. Refresh re-extracts
existing sources. Frozen reports keep previously stored facts. OpenCode forks remap IDs
and may omit parent_id: exact message metadata predating session creation and
matching an earlier session is copied history. This is an inference, not fuzzy
text similarity. Indexing all messages before classification makes it independent
of insertion order. OpenCode output excludes reasoning in its source format;
normalization adds it once. See the upstream [session implementation](https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/session/session.ts).

Gemini CLI (`--agent gemini`, `--gemini PATH`) reads `session-*.json` and
`session-*.jsonl` below `~/.gemini/tmp`, or a supplied single file. It uses
session/message IDs and preserves observed usage across JSONL rewinds; metadata
checkpoints and copied message IDs do not add usage again. Input includes cached
input; candidates plus thought tokens are output. Missing counters stay unknown.
See the [upstream recording types](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingTypes.ts).

Antigravity (`--agent antigravity`, `--antigravity PATH`) reads local SQLite
conversation databases under `~/.gemini/{antigravity,antigravity-cli,antigravity-ide}/conversations`.
A supplied directory or single database overrides discovery. A read-only SQLite
snapshot includes committed WAL changes; raw trajectory/step/generation metadata
participates in the change fingerprint. Only usage fields in Cortex protobuf
metadata are extracted (see `src/adapter/antigravity.rs` for the observed wire
schema). Response IDs deduplicate copied generations; without them the trajectory
ID and generation index identify an event. Timestamps use the earliest referenced
step creation time; absent times remain unknown. Input adds fresh, cache read and
cache write counters once; output already includes thinking. Omitted proto3 scalar
counters are zero only inside a recognized usage message. Missing usage messages
and malformed protobuf produce coverage warnings. Retry-only usage is not inferred.

Both new adapters currently support usage only: project attribution, prompt/tool
outcomes, config inventory and monetary cost are unavailable. Empty failure or
inventory results do not prove absence of failures or settings. Logged tokens do
not establish subscription quota weight or money paid. Session text, system
prompts and tool schemas are never retained in the normalized store.

Reports default to 50 rows, flag truncation, accept a maximum limit of 10,000,
and emit one JSON object. Date boundaries use UTC, with inclusive since and
exclusive until. `analyze --dry-run` resolves persisted roots exactly like a refresh without
creating a DB. An explicit home resets saved roots. An absent or empty directory
is reported only until it has matching inputs. Missing files keep their history.
The output database must remain outside input roots even before they exist.
`analyze` rejects `--frozen` even in preview mode. Other commands with `--frozen` open the DB
read-only. CLI validation precedes writes. Exit codes are 0 for success with
explicit coverage gaps, 1 for runtime/input errors, and 2 for invalid arguments.
Usage, failure and prompt reports stream filtered normalized events from SQLite
into per-group accumulators, retaining only counters and at most three evidence
examples per group. All sections of a report share one read snapshot, including
doctor's separate per-kind queries. Usage sums remain checked unsigned sums with per-counter
coverage; overflowing sums are NULL. Edit-burst detection still needs the matching
edit timeline. Evidence is indexed by agent, session and path. Epochs use
floor division even before 1970. Inventory counts traces in one pass, keeping
only per-skill counters. Source details are limited in SQLite. Source totals
still cover all matching files. Row limits bound output, not the events needed
for exact totals.

Input JSONL files, ATIF JSON files, and the OpenCode/Antigravity databases are opened read-only. Stored multi_* facts
contain counters, classifications and source references, never prompt bodies,
command bodies, configuration bodies or authentication material. Claude project configuration that resolves to the global configuration root is
not catalogued again under project scope. Hook surfaces are excluded from the
multi-agent inventory because their IDs contain command, prompt or URL bodies.
The upstream Claude tables retain their existing bounded error excerpts. Evidence
references use one-based JSONL lines, ATIF step IDs, or SQLite table and row IDs.

Runtimes can write machine context as user-role text. The shared adapter prompt
boundary excludes empty text and known leading markers for harness instructions
(`AGENTS.md`, permissions, environment and plugin context), abort/subagent/task
notifications, external-app notices, user-interruption notices and Claude
continuation summaries. Leading whitespace is ignored. Markers quoted inside a
human request or code fence do not suppress that request. This is a conservative
prefix heuristic, not proof of human authorship for all remaining text; core
prompt classification remains format-independent. Native metadata exclusions
(such as Claude `isMeta` and OpenCode synthetic/ignored parts) still apply.
Refresh re-extracts cached sources after this change; `--frozen` reads the
previously extracted facts without reclassifying them.

A Codex command lifecycle record with explicit exit code 1 and empty output is not a failure when its command is a standalone `rg` search: ripgrep uses this status for no matches. Recognition is conservative (direct argv, or a simple `sh` / `bash` / `zsh` `-c` / `-lc` invocation). Shell comments, composition, redirection, expansion, missing fields, nonempty output and other exit codes retain the existing failure behavior. Like other successful commands, no-match searches do not emit failure events. Refresh invalidates cached extraction from before this change; `--frozen` does not reinterpret an older store.

Pi and OMP codemode results can include successful output beside a script error.
Only the error determines its failure category: structured `details.scriptError`
with `details.codeMode` takes precedence. The known `Script failed` text envelope
uses its final `Script error` section, excluding the tool-call summary. This
format knowledge stays in the Pi adapter; ordinary tools and unrecognized
envelopes retain full-result classification. Failure counts and evidence remain
unchanged. Refresh re-extracts previously cached sources; `--frozen` keeps their
stored classifications.

User classifications, error categories and edit bursts are heuristics. An edit
burst identifies repeated edits, not a proven unsuccessful repair. The stuck
report explicitly emits `signal: "edit_density"` and
`proves_failed_repair: false`; no failed-validation chain is inferred from edits
alone. Catalogued configuration is not evidence that the agent loaded it.
Inventory separates
whole-definition `static_tokens`, estimated `startup_tokens`, and
`on_demand_tokens`, with `load_mode` and `startup_measurement`. Claude catalog
entries preserve the existing adapter's cost and load-mode semantics. Other
runtimes' load modes and startup/on-demand costs remain NULL until their loading
contracts are known; file presence or size is not evidence of startup cost.
Skill reads and explicit invocations are reported separately; lack of traces
is never called unused. Global entries are shadowed by a same-agent, same-kind,
same-ID project entry for traces from that project, so one trace does not count
against both entries.

Acceptance checks cover synthetic multi-agent input through CLI output,
incremental retry, cumulative resets, copied forks, missing fields, malformed
tail recovery, source safety, upstream Claude tests, and real local input.
Commands must terminate with closed stdin and work outside the checkout.

OMP is reported separately from pi using the shared session JSONL family, with
`--omp` overriding `~/.omp/agent/sessions`. Older stored roots without OMP remain
readable and acquire the default root on refresh. OMP reasoningTokens is an
output subset; developer context and credential/title/service metadata is never stored as content.
Known observation-pack ledger records are auxiliary, not session events: report
how many were excluded in source warnings, without calling them unknown session
records or counting their originalTokens as model usage. Unrecognized ledger
shapes still report unknown records. OpenCode's total counter is optional when
the component counters permit a derived total; malformed explicit counters
remain coverage warnings. Refresh invalidates previous adapter-version caches.

Devin CLI is selected as `devin`. It reads local ATIF v1.7 JSON transcripts
from `$XDG_DATA_HOME/devin/cli/transcripts` (default `~/.local/share/devin/cli/transcripts`)
or a directory or single file supplied via `--devin`. Older stored roots acquire
this default on refresh. Session ID and step ID identify events. Agent steps
with metrics report usage; prompt tokens already include cache reads, and
completion tokens are output. Missing counters stay unknown. Final metrics
are not counted a second time. User steps contribute prompt classifications
without storing the text. Project, tool outcomes, config inventory, and costs
are not inferred from these transcripts.
