# Local worker (standalone, bounded)

Ringo has two local-model paths, and this page covers both. They share no code:

- The standalone Python worker (`python3 -m local_worker`, the `local_worker/` package), described from the next
  paragraph on. It refuses live generation until a runtime is certified, and it never writes into the owner's
  folder.
- The experimental `ollama` agent (`@ollama`, run as `ringo local-worker` from `cli/src/local_agent.rs`). It does
  live generation and edits the owner's folder. See
  [The experimental ollama agent](#the-experimental-ollama-agent-ollama) below.

This is the first deliverable of `OPENCODE-LOCAL-WORKHORSE-HANDOFF.md`: an
independent local inference worker with versioned input/output, a real deadline,
bounded checks and a local-only routing policy. It has no dependency on the
shell, the task/evidence gateway, `harness.py`, `backends.py` or the provider
registry. No candidate is written into the owner's working tree.

Status: **implementation only**. No model was installed, no Ollama runtime was
started and no live benchmark or model comparison was performed. The reported
cancellation proof comes from a deliberately hung loopback HTTP request that
observes the server-side disconnect; it is not a measurement of a live Ollama
build. Exact tokenizer accounting is not available to this standalone module,
so input size is checked with a one-token-per-byte upper bound (true for any
tokenizer) and an oversized assignment is rejected rather than truncated. The
configured model digest is compared with Ollama's local `/api/tags` before
each attempt; a missing or mismatched digest fails closed. This observes a mutable
tag, so results report `digest_observed`, never verified generation weights.

## Layout

| File | Purpose |
| --- | --- |
| `local_worker/schemas.py` | Versioned assignment/result contracts, canonical digests, strict JSON, path safety |
| `local_worker/config.py` | Loopback-only execution config and model pinning |
| `local_worker/candidate.py` | Strict model-output parsing; rejects malformed, stale, binary and out-of-scope edits |
| `local_worker/control.py` | Monotonic deadline, cancellation flag, owned-socket shutdown guard |
| `local_worker/adapters.py` | Ollama `/api/generate` NDJSON adapter; explicit refusal of cloud/auto |
| `local_worker/prompts.py` | Bounded prompt assembly and context-budget rejection |
| `local_worker/checks.py` | Linux bubblewrap checks, capped private output, process-group cleanup |
| `local_worker/workspace.py` | Detached git worktree (or slice-only snapshot for fixtures) and candidate application |
| `local_worker/ledger.py` | Durable operation records outside the checkout; conflict and restart handling |
| `local_worker/runner.py` | Bounded two-attempt orchestration and result assembly |
| `local_worker/cli.py` | `validate`, `run`, `reconcile` |

## Live execution blocker

`run` refuses live Ollama generation until server-side cancellation has been
verified against the actual supported runtime. The mock HTTP tests prove client
socket cleanup only. There is no configuration switch that certifies a runtime;
adding a real certification workflow is a separate deliverable. `validate`,
offline adapters and deterministic checks remain available. Process-tree cleanup
for checks requires Linux with bubblewrap and usable namespaces; other systems
fail closed without a host execution fallback. Checks see system binaries and
their disposable workspace, with no network, owner home, checkout or ledger. A blocked live
`run` exits 2 with a diagnostic on stderr, no JSON on stdout and no result artifact;
this is an exception to the execution output contract below.

## Boundaries

- At most **two** local inference calls: one candidate, one repair with bounded
  check/validation feedback. A malformed candidate is **not** silently repaired
  by a hidden parsing call. A timeout consumes its attempt.
- All configured checks run as **one suite per parsed candidate**, at most
  **two** suites per job (one per attempt). A candidate is ready only when every
  check in its suite passes. Check argv comes from the assignment, never from
  the model; no shell is used. Raw output goes to a private diagnostics
  directory, never into the result.
- One 180-second wall deadline covers inference and checks, with a short
  separately bounded cleanup allowance. The HTTP adapter shuts down only the
  socket it owns when the deadline fires; it never kills a shared daemon.
- `local` is the only implemented policy. `cloud` and `auto` are recognized and
  refused explicitly, so a local job cannot silently send material remotely.
- The operation ledger and all run artifacts must live outside the repository
  checkout. The CLI rejects ledger/result paths inside the checkout.

## Assignment and result

Both are strict version-1 JSON objects. Unknown fields, duplicate JSON keys and
NaN/Infinity are rejected. The assignment carries: IDs, objective, owner
constraints, base revision, allowed paths, identity-bound text slices and
host-configured checks. It never carries a raw conversation transcript.

The result carries: terminal status, phase, worker identity with digest
observation, wall deadline and elapsed time, per-attempt operation
IDs/fingerprints/usage,
per-check status and output digest, changed paths, candidate digest and a
candidate artifact reference, uncertainty flags, errors and cleanup summary.
A `candidate_ready` result still needs a person or the later gateway to accept
it; it is an attributed local claim, not verified evidence or owner instruction.

## Configuration example

No command below installs anything. They are the exact commands for a verified
setup; setup itself requires separate owner authorization.

```json
{
  "schema_version": 1,
  "policy": "local",
  "endpoint": "http://127.0.0.1:11434",
  "model": "qwen3.5:4b-q4_k_m",
  "model_digest": "sha256:<exact digest from ollama list / GET /api/tags>",
  "runtime_version": "<verified ollama version>",
  "quantization": "<verified quantization>",
  "context_tokens": 4096,
  "max_output_tokens": 1024,
  "job_deadline_s": 180,
  "cleanup_allowance_s": 10,
  "attempt_deadline_s": 120
}
```

## Commands

```bash
python3 -m local_worker validate --assignment ASSIGNMENT.json --config CONFIG.json
python3 -m local_worker run \
  --assignment ASSIGNMENT.json --config CONFIG.json \
  --ledger-root PRIVATE_DIR --result-dir PRIVATE_DIR \
  --repo /path/to/repository --request-id JOB_ID
python3 -m local_worker reconcile --ledger-root PRIVATE_DIR
```

`validate` performs no inference. `run` prints one compact JSON line with the
terminal status, result path, call/check counts and usage; exit 0 means
`candidate_ready`, 4 means another terminal status, 2 means bad input/config.
An interrupted `running` operation is never retried automatically: run
`reconcile`, which marks it `unknown` and requires a person to resolve it.

## Tests and remaining work

```bash
python3 -m unittest discover -s tests -q
```

The fake-runtime tests pin the exact two-call/two-suite ceiling, deadline
behavior, no-cloud-call rule, cancellation cleanup, malformed output bounds,
request-ID conflict handling and the hung-request server-side stop. Live
smoke, the 12-task development comparison and opt-in gateway integration are
later deliverables and are not authorized by this implementation.

## The experimental ollama agent (`@ollama`)

`@ollama` is **experimental and opt-in**. It is not the Python worker above, and none of that worker's
certification, two-call ceiling or worktree isolation applies.

- **Setup.** First-run setup lists `ollama` when the `ollama` program is on PATH, but leaves it unselected:
  pressing Enter never sets it up, and `ringo doctor` checks it only once it is set up. To add it, type `ollama` at
  `ringo setup` (or `/setup`). The turns need a model the agent can call. By default that is `ringo-coder`: run
  `ollama pull qwen2.5-coder:7b`, then `ollama create ringo-coder -f` with Ringo's
  `scripts/ringo_coder/Modelfile.ringo-coder`. Setup prints these commands, with the file's whole path when this
  install has a copy.
- **What a turn does.** The shell runs `ringo local-worker`, which makes live calls to an OpenAI-compatible
  endpoint. The endpoint is `RINGO_LOCAL_URL` (default `http://127.0.0.1:11434/v1/chat/completions`); plain HTTP
  goes only to a loopback host unless `RINGO_LOCAL_ALLOW_REMOTE=1`. The model is `RINGO_LOCAL_MODEL` (default
  `ringo-coder`), and the window is `RINGO_LOCAL_WINDOW` (default 32768).
- **Tools by mode.**
  - Read mode: `read_file`, `ringo_hydrate` and `ringo_evidence_search`.
  - Ask and auto mode add `write_file`, which edits the **owner's folder** as any agent's turn there does (with
    `/undo` where Ringo can take one). Paths are confined to the folder: no absolute paths, no `..`, no symlink
    that leads out.
  - `run_command` exists in **ask** and **auto** mode, and each command waits for you, unless you turned commands on
    for good with `RINGO_LOCAL_COMMANDS=1`: then auto mode runs them unasked. It runs `/bin/sh -c` in the folder
    with **no OS sandbox**, and its process group is killed after `RINGO_LOCAL_COMMAND_TIMEOUT_S` seconds (default
    120). A command an always-ask rule names (Ringo's own, such as `sudo` or a force push, and the owner's
    `permissions.json` ones) always waits for you. Where nobody can be asked, such as in an unattended run, ask mode
    runs no command and auto mode refuses the ones on that list.
  - With `RINGO_NATIVE_TOOLS=1` these tools make way for one, `do`, which the model calls in plain text
    (see [native tools](NATIVE-TOOLS.md)). The same modes and refusals hold.
- **What it keeps.** These live in the session folder (`~/.local/share/ringo/shell/<session>/`, private to the
  owner, outside the repository):
  - `local_threads/*.json`: the whole conversation, file contents included;
  - the evidence store (`evidence/blobs/`) of folded tool output;
  - the state ledger, `state_ledger.jsonl`: the owner's rules (from the owner's own words only), failed approaches and,
    with [a local model set for it](SHELL.md#a-local-models-quotes), quotes of agents' replies;
  - `compaction_receipts.jsonl` and the `spans.jsonl` hash chain, which `ringo trace-audit SESSION_DIR` checks.
- A fresh `@ollama` conversation always opens with Ringo's `<ringo_epoch_brief>` (owner rules and evidence
  handles). Claude and Codex get it only with `RINGO_EPOCH_BRIEF=1`, and the `ringo_ctx` tools only with
  `RINGO_CONTEXT_MCP=1`. Both are experimental too, as is `RINGO_EDIT_TX_GUARD=1`, which keeps a warm
  conversation after a turn that edited files and ran no command where the cost model would start fresh. Ringo
  keeps the ledger and the `spans.jsonl` chain for Claude, Codex and agy turns as well; `/trace` shows the chain's check.
  agy reports a token count only. Claude and Codex record up to 32 reasoning stretches per turn in `trace.jsonl` and as `thought` spans: how long, the
  headlines the CLI showed, and the reasoning-token count when the CLI reported one (or Claude's estimate when it
  did not). A reported zero stays zero. A missing field stays absent.
