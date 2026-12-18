# Shared tasks, assignments and evidence

Ringo can persist an owner task, hand a bounded assignment to a fresh or resumed agent conversation, register
immutable evidence snapshots and serve both agents the same evidence through a read-only gateway. This page
describes what exists, the state it keeps, the wire shapes and the limits. The shell reference (`SHELL.md`) covers
`/task` itself; the plan is `RINGO-TASK-ENGINE-PLAN.md`.

Gateway capabilities

| Capability | State |
| --- | --- |
| Persistent repository-bound tasks, owner updates, attached agent jobs | Phase 1, `/task ...` |
| Versioned full and delta assignments with durable acknowledgement | Implemented |
| Registered immutable evidence with opaque, task-scoped IDs | Implemented |
| Read-only `discover`, `task_read`, `evidence_read`, `evidence_search`, `batch_read`; opt-in `select_read` | Implemented |
| `ringo tools` stdin/stdout adapter | Implemented |
| Configured checks and model-producing reviews | Not in this milestone |
| Task-bound MCP and host-side evidence selection | Implemented, opt-in, off by default |

## Opt-in evidence delivery and task-bound MCP

Both parts are off by default. Each is turned on by its own environment variable, read once when the session
starts: `1`, `true`, `yes` or `on` (trimmed, any case) turns it on; unset or any other value leaves it off. With
both off, a task turn is the same as without them: the same arguments (Claude's read turns keep `--safe-mode`),
no MCP server, the same prompt and assignment text, and no optimization telemetry.

- `RINGO_GATEWAY_ORCHESTRATOR`: host-side evidence delivery. On a selected-task turn, after the assignment is
  published, the host ranks the registered evidence that the turn's assignment grants against the current prompt
  and task objective. Up to three bounded UTF-8 excerpts go ahead of the assignment, framed as
  `RINGO REFERENCE MATERIAL (begin)` / `(end)`: file contents and agents' replies, never the owner's words or
  instructions. Each excerpt says whether it is complete or cut. Evidence that matches nothing, pages that are not
  UTF-8 text (binary, or text cut inside a character) and an attached job's `events.jsonl` are never sent. An excerpt already delivered on the same
  uncompacted conversation (same evidence ID and digest) is not sent again. A block that would pass the owner's
  prompt ceiling is left out whole, never clipped.
- `RINGO_TOOLS_MCP`: Claude and Codex read task turns get `ringo tools --mcp` over stdio as `ringo_tools`,
  exposing `select_read` and `batch_read`. The host passes `--task` and `--assignment` to bind both to the turn's
  task and assignment grant. Mounting it takes Claude's read turns out of `--safe-mode`. Antigravity uses the
  host-side delivery only.

When a turn resumes without a new assignment, Ringo uses the assignment that conversation acknowledged and its
grant. If that grant cannot be established, Ringo neither delivers evidence nor mounts the tools on that turn.
With either part on, the job's `optimization-telemetry.json` records the calls and per-call outcomes, and the
input tokens priced with the agent's cache prices (`priced_input_permille`). A mounted server alone does not
establish that the provider used a tool or that tokens were saved.

## Where state lives

Everything stays outside the repository, in the state root (`RINGO_RELEASE_HOME`, else
`~/.local/share/ringo`):

```text
tasks/<sha256(repository)>/                    one task per folder
task-assignments/<sha256(repository)>/<task>/  assignment records and native-thread cursors
task-evidence/<sha256(repository)>/<task>/
  blobs/                                       immutable snapshot bytes
  records/                                     one opaque record per snapshot
  latest/                                      one pointer per registration origin
  published/                                   one marker per issued evidence ID
```

The modules are `cli/src/task.rs`, `cli/src/task_assignment.rs`,
`cli/src/evidence.rs` and `cli/src/gateway.rs`. The shell wires assignments in `cli/src/lib.rs`.

## Assignment context

`AssignmentStore::stage(task, agent, native_thread, policy)` builds deterministic text and an unpublished
candidate. The shell admits the entire assembled prompt before calling `publish`: a refused host byte ceiling
publishes no assignment, evidence identity or grant. `prepare` remains the stage-and-publish convenience API;
`measure` renders the same bytes without publishing anything. Staging may populate the private snapshot cache.

- A **full** assignment (no acknowledged cursor on that native thread) carries the exact owner objective,
  constraints, accepted decisions, rejected/retracted approaches as negative evidence, next action, unresolved issues, registered artifact metadata and whole attributed
  agent replies. Proposed decisions are reported as an omission, never promoted to owner instructions.
- A **delta** assignment (the thread acknowledged an earlier assignment) carries only what changed since that
  acknowledged revision, occurrence-aware, so duplicates and modified sections behave sensibly. A delta with
  unchanged required state is normally not sent; an undelivered claim that now fits under a larger budget does make
  one (a claim-only delta), while a claim that still does not fit is not repeated as an unchanged omission notice.
- Required owner state is never truncated. If it does not fit `DEFAULT_CONTEXT_BUDGET` (32 KiB), preparation fails
  with an actionable `RequiredStateOverflow` error naming the needed and allowed bytes. Nothing is sent, no
  assignment or cursor is written, no evidence identity is published and no model call is made. Immutable snapshot
  bytes may already exist in the private content-addressed cache; they remain undiscoverable without a published
  pointer. As with any launch that fails before dispatch, the shell records the turn as failed (and a write turn may
  already have an unused worktree).
- Optional agent claims are whole, bounded excerpts (4 KiB each). An omitted claim is listed in the manifest with its
  reference, evidence ID, byte count and reason; if the omission row itself would not fit, the oldest included claims
  are evicted with their own omission rows. Only required state plus full honest accounting can fail closed.
- The assignment ID is content-derived (`a-<24 hex>`), and the rendered text includes an inclusion/omission manifest
  plus the exact task revision. Its identity includes a renderer version, so changed text cannot collide with old
  immutable records. Legacy records and acknowledged delta chains remain readable.

Conflicting delivery acknowledgements invalidate the native thread baseline, so its next assignment is a full refresh.
A completed root-provider compaction also invalidates every task cursor for that agent and native thread. The native
conversation stays intact and cumulative token accounting continues. A pending full-refresh marker is saved with `/keep` and normal shell restart and survives invalidation errors; it clears only after cursor invalidation succeeds and the new full assignment is
acknowledged. Other threads and subagent compactions do not change this baseline.
Acknowledgement is separate from preparation. A prepared assignment advances a native thread's cursor only after a
provider note proves the model worked in that turn — a step, a tool action, a partial reply, a reply, or usage this
turn actually added. A created turn or thread, process start, or a zero-token usage report does not acknowledge
delivery. A cumulative usage report counts as work only when this process has already observed that thread's earlier
total: after a restart the restored watermark can lag a turn that crashed after the provider advanced, so the first
cumulative report is history, not evidence, and that turn needs a model action or reply to acknowledge. A launch that
fails before dispatch — including a failure to create the job's stderr file — leaves the job failed (not running),
and both the cursor and the conversation retryable. Parser events are scoped to the running thread (the
parser is fresh per turn and ignores events whose thread id differs), so notes from another thread cannot
acknowledge a turn; cumulative usage is additionally gated by the per-process observation set described above.

## Evidence identities

A task artifact reference or attached job log path is a **label, not a read capability**. Registration:

1. opens the source beneath its authorized root without following symlinks (repository and job roots use a strict component-by-component
   `openat(O_NOFOLLOW)` walker),
2. copies at most 1 MiB into private state,
3. issues `e-<24 hex>`, derived from task, origin and content digest.

Registration is idempotent for unchanged content. An owner artifact origin is derived from its reference, not its
position, so removing an earlier artifact can never rebind a later one to an old snapshot. A declared identity that
no longer matches the live bytes yields `stale` and issues no new capability. A missing job output recovers its last
snapshot. Superseded snapshots stay readable by their own IDs; there is no automatic deletion in this milestone.
Missing or corrupt snapshots are reported (`missing_snapshot`, `corrupt_snapshot`) and are never replaced by the live
source.

Registration is split into staging and publication. Staging writes the immutable bytes and records but issues no
discoverable identity; publication writes a per-ID marker under `published/` and the latest pointer. An assignment
preparation stages first and publishes only after every budget check passes, so a refused preparation leaves at most
a reusable private cache. A staged ID reads as unknown — even to a caller that can derive it — until its marker
exists; a latest pointer naming a never-published record is reported unavailable, not followed.

`EvidenceStore::registered(task)` lists the latest registration per origin without registering anything. A pointer
that is a symlink, unreadable or names a record outside the task's scope is listed as `unavailable`, not followed.

## Read-only gateway

`Gateway::new(state_root, repository)` is transport-independent. `dispatch(&Value)` accepts a parsed request and
`dispatch_bytes(&[u8])` bounds the raw input before parsing. Neither makes a model call, runs a shell, mutates a task
or starts nested work. The read path is also mutation-free on disk: the stores validate scope and compute paths
without creating directories or locks, and reads only open and validate existing files.

### Envelope

Request:

```json
{ "protocol": 1, "request_id": "r-1", "op": "evidence_read", "params": { "task_id": "t-...", "evidence_id": "e-..." } }
```

Response, success:

```json
{
  "protocol": 1, "request_id": "r-1", "op": "evidence_read", "ok": true, "task_revision": 7,
  "result": {
    "task_id": "t-...", "evidence_id": "e-...", "digest": "sha256:...", "total_bytes": 4096,
    "offset": 0, "bytes_returned": 4096, "truncated": false, "encoding": "utf8", "content": "..."
  }
}
```

Response, refusal:

```json
{ "protocol": 1, "request_id": "r-1", "op": "evidence_read", "ok": false, "task_revision": null,
  "error": { "code": "unknown_evidence", "detail": "no registered evidence e-... belongs to task t-..." } }
```

`ok` is the authority; a structured refusal is still a completed request. A refusal echoes `request_id` and `op`
only when they are within their validated bounds, so an oversized request cannot make its own refusal exceed the
response limit.

### Operations

| Op | Parameters | Result |
| --- | --- | --- |
| `discover` | `only?` | the standard tool catalog and host limits, or the `select_read` definition and the same limits with `"only":"select_read"` |
| `task_read` | `task_id`, `task_revision?`, `include_validator?`, `if_none_match?` | bounded owner state and registration metadata, or an opt-in unchanged receipt |
| `evidence_read` | `task_id`, `evidence_id`, `max_bytes?`, `offset?`, `cursor?`, `assignment_id?` | one bounded slice of an immutable snapshot |
| `evidence_search` | `task_id`, `evidence_id`, `query`, `mode?`, `ignore_case?`, `max_matches?`, `offset?`, `cursor?`, `assignment_id?`, `context_lines?` | matches and bounded excerpts from one verified immutable snapshot |
| `batch_read` | `steps` (≤ 8 `{tool, params}`) | independent `task_read`/`evidence_read`/`evidence_search` results with per-step status and `complete` |
| `select_read` | task and [read intent](#select-one-read) | the selected operation's envelope, including its name in `op` |

#### Select one read

A host can send `select_read` to describe the information it needs. The gateway selects and executes one
existing read. A host with the request contract can call it directly. To discover selection, pass
`{"only":"select_read"}` as `discover` params. On a successful response, check that the catalog contains a
tool named `select_read` before using it. If an older gateway refuses the filter or the response lacks that
tool, use the standard catalog from parameterless `discover` and choose an explicit read operation.

Each intent requires `task_id` and accepts an optional `task_revision`.

| Intent | Additional parameters | Selected operation |
| --- | --- | --- |
| Task state | `include_validator?`, `if_none_match?` | `task_read` |
| Evidence at a position | `evidence_id`, either `offset` or a read `cursor`, `max_bytes?`, `assignment_id?` | `evidence_read` |
| Evidence matching a pattern | `evidence_id`, `pattern`, `match?`, `mode?`, `ignore_case?`, a search `cursor?`, `assignment_id?` | `evidence_search` |

Patterns are literal by default. The default `match` is `"first"` and returns at most one match with the
ordinary per-match excerpt. Use `"diagnostic"` for one match with a line of context on each side, subject
to the existing excerpt limits. Use `"all"` to page through the matches with the standard search page size.
In an `"all"` page, a hit may carry `excerpt_ref`, the zero-based index of an earlier full hit in that
page's `matches` array. The two hits share the exact excerpt, including its encoding, source span and clipping
flag. To reconstruct a full record, copy `excerpt_start`, `excerpt_end`, `excerpt_lines`, `excerpt_truncated`,
`encoding` and `excerpt` from the referenced hit. Keep the current hit's `start`, `end` and `line`.
When `truncated` is true, send another `select_read` request with all the original search `params`,
including `match` when supplied. Add or replace only `cursor` in `params`, using `result.next_cursor` from
the previous page. Repeat until `truncated` is false for a complete search.
For hits with partially overlapping excerpts or when neighboring lines matter, use the explicit
`evidence_search` operation with `context_lines` to merge source windows within each page.

On a valid selection the response `op` names the operation that ran, including when that operation refuses
the request. The result, absence note, revision, cursor and error semantics are those of the named operation.
Conflicting or unrecognized selectors return `invalid_request` with `op: "select_read"` before a read. For
example, a pattern with an offset is ambiguous. Batches accept only explicit operations.

For a task state read that the host plans to retain, set `"include_validator":true` to get a validator
with the full projection. Confirm a retained projection by passing its validator as `if_none_match`. After
cache loss, omit `if_none_match` to recover the full projection and request a validator again if needed.

#### Reconfirm task state

Send `task_read` with `"include_validator": true` to get the full projection with an opaque `result.validator`.
Keep the complete result and pass its validator back in `if_none_match` on a repeat read. Both parameters are
optional. Passing `if_none_match` alone also requests a fresh validator if the projection changed.

The following compact result comes with `ok: true` on an exact match.

```json
{ "task_id": "t-...", "revision": 7, "validator": "task:...", "unchanged": true }
```

Reuse a cached projection only after a successful receipt with the same task, revision and validator in the same
scope. The host owns the cache and keeps it isolated by repository, task and caller's authorized context. After
cache loss or compaction, drop `if_none_match` and request the full result with `include_validator: true`.
If a repeat returns a full result, use it in place of your cache. Older gateways can return that full result
without a validator. Reads that supply neither parameter keep the legacy result.

`task_revision` remains an independent precondition. If it fails, the response is `stale_task_revision`
even on a conditional read. Leave it out when you want the current state if the validator misses. A batch
applies the same rules to each step. Check the step status and receipt before reusing its cached state.

The validator covers the complete public projection for the bound repository and task, including registration
metadata. `task_read` exposes registered evidence IDs, digests and sizes while keeping private job directories
and request receipts out of the result. Changes to live source files or snapshot bytes can leave registration
metadata unchanged. Evidence tools still check their own scope and snapshot integrity. Reads that opt in to
validators refuse `assignment_id` with `invalid_request`.

`evidence_read` details:

- `max_bytes` must be at least 1 and is clamped to the 16 KiB read cap; the default is the cap.
- Every read verifies the whole snapshot (length and digest) before slicing it, so a same-length corruption is
  `corrupt_snapshot` even on a page that does not cover the changed bytes. A snapshot whose file length no longer
  matches its registration is refused the same way, never a short page with a cursor that cannot advance. Text is
  returned as `utf8`, other bytes as unpadded base64url.
- Valid UTF-8 with excessive JSON escaping is also returned as base64, keeping control-character pages within the response limit.
- `truncated` and `next_cursor` describe paging. A cursor binds protocol, task, evidence ID, digest and offset; a
  cursor naming other content or scope is `stale_cursor`. Cursors survive a gateway restart because they name
  immutable content, not process state.
- With `assignment_id`, the read is limited to the evidence IDs that assignment and its acknowledged base chain
  told that agent about. Each assignment persists that cumulative grant, so a long-lived thread's scoped read stays
  one record deep instead of failing at an arbitrary chain depth. An unknown or malformed assignment is refused; a
  broken chain is an error, never a wider grant. Without it, the read is task-scoped, which is the host's coarser
  grant. An `assignment_id` is an opaque capability: knowing a valid one grants the scoped read, because this
  milestone has no host identity to bind it to. The host is expected to pass only the ID it already gave that
  agent, and a future identity-bound milestone can tighten this without changing the wire shape.
- A parameter that is present but malformed (a null `assignment_id`, a string `task_revision`, a numeric `cursor`) is
  refused with `invalid_request`; it is never ignored in favor of a wider scope or an unchecked read.

### Search and recovery

`evidence_search` verifies the complete snapshot through the same authorization and integrity path as `evidence_read`.
It accepts a literal query by default, or `mode: "regex"` for Rust's linear-time regex syntax (no lookaround or
backreferences). Queries are 1–256 UTF-8 bytes. Regexes producing zero-length hits are refused; `ignore_case` is
available only for ASCII literal queries. Search returns 20 matches by default, at most 50, with byte and line ranges
and excerpts of at most 480 bytes. The 32 KiB response bound and batch deadline still apply.

Set `"context_lines": 1` to include a line on each side of a hit, such as a test name and an assertion adjacent to
repeated error markers. The accepted range is 1–5 lines per side. With this option, `matches` contains only each
hit's `start`, `end` and 1-based `line`. The result echoes `context_lines` and returns one `excerpts` array in
source order. Overlapping or adjacent windows share one excerpt within a response. Excerpts contain exact snapshot
bytes with half-open `start` and `end` byte offsets, inclusive 1-based `lines`, `encoding` and `content`.
`encoding` is `utf8` or `base64` (unpadded base64url).

The context window for each hit is capped at 2 KiB before merging. An excerpt's `clipped: true` means that cap
cut at least one contributing window, possibly inside a line or match. Use the offsets and `evidence_read` to
recover omitted bytes. `truncated` and `next_cursor` still describe additional matches. Each page merges its own
windows, so context can overlap across pages. Continue with the same query, `context_lines` and assignment scope.
Omit `context_lines` to use the original per-match excerpts, including for a one-line lookup.

Paging cursors bind task, evidence ID, content digest, query, mode, case rule and byte position. A read cursor cannot
be used as a search cursor, and a changed query refuses a stale cursor. Offsets retain whole-buffer regex context,
so paged word boundaries and anchors have the same meaning as a single search. A no-match result means only no
match in the scanned range of this snapshot; it establishes nothing about other evidence or the live repository.
Use `evidence_read` to recover the surrounding bytes when needed. Assignment scope is optional and has exactly the
same capability semantics as a scoped read. The task-bound MCP adapter enforces the assignment grant on evidence reads and searches.

### Host limits (fixed in code)

| Limit | Value |
| --- | --- |
| Batch steps | 8 |
| Concurrency per gateway instance | 2, excess refused `busy` (no queue) |
| Aggregate response envelope | 32 KiB |
| One read | 16 KiB |
| Request | 16 KiB |
| Request deadline | 10 s |

A batch runs steps in order under one deadline and one payload budget. Steps are independent, may fail or be skipped
individually, and are explicitly **not atomic**. A step that does not fit is reported as `{"status":"skipped",
"reason":"budget_exhausted"|"deadline_exceeded"}`. Each step's `tool` label is bounded to 24 characters, so a long
unknown tool name inside an otherwise valid request cannot push the response past its aggregate bound and erase
earlier successful results. The deadline is a soft cutoff for synchronous I/O: the gateway
stops starting steps, and a step that finishes past the bound keeps its result with `"deadline_exceeded": true` and
makes the batch incomplete (`complete: false`, plus a batch-level `deadline_exceeded`). A host that needs hard
cancellation bounds the process itself. Error detail is bounded to 512 bytes. Evidence content is untrusted data: it
is returned as a JSON field, never interpreted as instructions or paths.

### Refusal codes

`unknown_task`, `wrong_repository`, `corrupt_task`, `stale_task_revision`, `unknown_evidence`, `unknown_assignment`,
`corrupt_assignment`, `missing_snapshot`, `corrupt_snapshot`, `invalid_cursor`, `stale_cursor`, `budget_exhausted`,
`deadline_exceeded`, `busy`, `request_too_large`, `invalid_request`, `internal`.

## Command adapter

`ringo tools` reads exactly one request from stdin and writes exactly one response to stdout. It binds the enclosing
git project (as the shell does) unless `--repo` is given, and uses the normal state root unless `--state` is given.

```sh
$ printf '%s' '{"protocol":1,"request_id":"d","op":"discover"}' | ringo tools
{"protocol":1,"request_id":"d","op":"discover","task_revision":null,"ok":true,"result":{"tools":[...],"limits":{...}}}

$ printf '%s' '{"protocol":1,"request_id":"s","op":"select_read","params":{
    "task_id":"t-...","evidence_id":"e-...","pattern":"ERROR","match":"diagnostic"}}' \
  | ringo tools --repo /path/to/project
{"protocol":1,"request_id":"s","op":"evidence_search","task_revision":7,"ok":true,"result":{...}}

$ printf '%s' '{"protocol":1,"request_id":"b","op":"batch_read","params":{"steps":[
    {"tool":"task_read","params":{"task_id":"t-..."}},
    {"tool":"evidence_read","params":{"task_id":"t-...","evidence_id":"e-..."}}]}}' \
  | ringo tools --repo /path/to/project
{"protocol":1,"request_id":"b","op":"batch_read","task_revision":7,"ok":true,
 "result":{"results":[{"tool":"task_read","status":"ok","result":{...}},
                      {"tool":"evidence_read","status":"ok","result":{...}}],"complete":true}}
```

The adapter always exits 0 once it has written a response; exit 2 means it could not (bad arguments, unreadable
input, unwritable output, or a state root that cannot be opened). It is allowed for shell agents under `RINGO_CHILD`.

## Adapter limitations

- The MCP adapter exposes two read tools. It has no JavaScript runtime, arbitrary shell or MCP federation.
  Hosts without tool support can still receive a bounded textual assignment.
- `task_read` is task-scoped. It reports evidence IDs, digests and sizes, not contents, and it never emits private job
  directories, request receipts or file-read capabilities. Narrow grants belong to `evidence_read`'s
  `assignment_id`.
- No configured checks and no model-producing reviews are part of this milestone; no call count is claimed for them.
- Batches make zero model calls. Any token or round-trip savings are hypotheses to be measured, not promises.

## Migration notes

- `cli/src/task.rs` and its persisted task schema are unchanged; existing `/task` state keeps working.
- The new modules add state only under `task-assignments/` and `task-evidence/`.
- Artifact registration origins are now derived from the artifact reference. If an earlier build of this branch
  registered artifacts positionally (`artifact:<index>`), those pointers remain harmless private state; a later
  registration writes the new origin. Old snapshots stay in the private cache and become readable again once a
  registration publishes them (see the publication note below).
- Evidence IDs are issued by per-ID publication markers. State written by an earlier build of this branch has no
  markers: those IDs read as unknown until a later registration of the same task stages and publishes them again
  (unchanged content reuses the same immutable bytes and IDs). Assignment records written before cumulative grants
  existed are walked once within the reader's bound, then persisted with the grant.
- Superseded snapshots are retained. Deleting them is a future, explicit retention policy, not a silent behavior.

## Validation

```sh
cargo test --lib
cargo test --bins
cargo test --test engine
cargo test --test gate_scenarios --features turnrun
python3 -m unittest discover -s tests -q
```

The integration test `a_read_only_batch_serves_the_same_evidence_across_agents_and_a_restart_without_a_model_call`
covers the acceptance path: task → bounded handoff naming evidence IDs → batch through `ringo tools` → structured
refusal → shell restart → the same revision and evidence bytes, with the fake provider's call log unchanged.

## Task checks status

Explicit task checks use `/task check run REQUEST_ID SECONDS COMMAND` and
`/task check cancel CHECK_ID`. Commands execute through `/bin/sh` in the selected
Git repository on Unix, with no model calls. Task-linked model review remains a
separate follow-up; see OPENCODE-TASK-VERIFICATION-HANDOFF.md.

The request ID durably claims a launch. Repeating the same request and arguments
returns its record; different arguments are refused. A crash after reservation
can leave an unknown outcome. Ringo never automatically reruns it, recovers a PID
from disk, or treats a passing check as task acceptance. Use a new request ID only
after inspecting the earlier operation.

`/task progress` shows outcomes, missing output, truncation and source staleness.
Each stream retains at most 512 KiB in private state; completed outputs and their
record are available through the existing immutable task-evidence registration.
HEAD, index entries and tracked/non-ignored untracked contents identify source
(up to 10,000 files / 128 MiB). Ignored files, external inputs and services are not
covered. Unreadable or larger trees refuse launch. Checks run in the owner's
repository, not a sandbox, and can edit it. A changed source invalidates freshness.

Timeouts (1–3600 seconds) and cancellation kill the owned process group; commands
that deliberately create a separate session can escape that group. Forcibly terminating or
crashing Ringo can leave a command alive: recovered records are unknown and no
recovered PID is signalled. At most three checks run per shell process. Existing
model-job limits are separate. Windows and non-Git folders refuse before launch.

Source identities are bounded samples before and after execution, plus an asynchronous
sample when progress is opened. Matching samples do not attest that the live tree
stayed unchanged during a check. Reopen progress if source sampling is pending.
Git enumeration is capped at 4 MiB per command with a two-second deadline;
content sampling allows at most 10,000 files and 128 MiB. Sampling runs outside
the interface thread. Unsupported or unreadable inputs refuse execution.

Restart refuses while checks have live supervisors. Orderly shell shutdown cancels
owned checks and waits for cleanup; forced process termination can still leave
commands alive. Reservation deduplication covers process crashes, not a guarantee
of exactly-once execution across host power loss. A check artifact's declared
`check-command-sha256:` identity binds its command and timeout; each published
output snapshot separately binds its bytes. A mismatched declaration grants no evidence.
