# Live tool comparison

Use a disposable, trusted development environment. This spends subscription turns with
`--live`. Source and prompts go to the providers. Model edits and graders can execute
code with your account's privileges. A fresh Git tree prevents accidental sharing of
edits but provides no security isolation. Keep secrets out. Use a separate machine
or sandbox for untrusted inputs. This is for development, outside protected evaluation.

Build the example and binary together from the revision under test. Strict needs a
revision with strict mode and telemetry. The default is `--candidate additive`.
From the repository root on macOS or Linux, using Python 3.11+:

```sh
(cd cli && cargo build --locked --release --bin ringo --example bench_turn)
python3 scripts/bench_live_tools.py "$SUITE" "$NEW_OUTPUT" --repeat 2
python3 scripts/bench_live_tools.py "$SUITE" "$NEW_OUTPUT" --repeat 2 --live
```

Both paths must be outside Git. The output must be new and outside the suite. The first command with
Python validates the inventory without starting a model. Use `--build DIR` to point
to another build containing ringo and examples/bench_turn. Baseline disables
Ringo native tools. Strict requests exclusive mode. Additive adds the file steps of do
and takes some of Claude's file tools away. Use `--candidate both` for these three. Use
`--candidate all` for all five: it adds cli, which is `RINGO_NATIVE_TOOLS=cli`, and choice, which is
what `RINGO_NATIVE_TOOLS=1` gives, the provider's own tools and all of do with a short description. The provider's subagents are off
there and do has helpers instead. So choice against additive measures several changes at once.
The summary of that pair uses only matched tasks and repeats.
Rebuild the example and binary together. An unconfirmed tool offer is incomplete.
An offer confirms launch configuration, not successful use. Use
`--candidate choice` for just baseline and choice. Baseline still uses the Ringo
session launcher. Inspect provider settings for suppressed tools before attributing
differences to guidance. A provider-specific
replacement would require a separate implementation.

## Two choice builds

Use `--candidate choice --build REF --choice-build NEW` to compare two binary
directories, both in choice mode. The arms are named reference and candidate. Each
repeat schedules four fresh sessions per task and provider: one pair, then the same
pair in reverse order. The seed picks which build leads first. Neighboring tasks
alternate the leader, and each task switches it on the next repeat, so use an even
number of repeats. The plan pins both sets of binaries.

first.json and repeat.json report the two pairs separately, next to summary.json.
They describe order only. Provider caches can already be warm or can expire between
requests, so do not infer a cold cache from a fresh session. Look at the cache_read
and cache_write totals instead. `bench_outcomes.py "$NEW_OUTPUT" reference candidate`
reads these runs too.

## Private suite contract

Create suite.json with a models object mapping claude and/or codex to explicit
model IDs, and a tasks object mapping unique directory names to read or write.
Each task directory holds these files.

- source/ contains a clean exported tree, without Git metadata or symlinks.
- prompt.txt is sent unchanged to the session launcher.
- grade.py is a trusted standalone Python program launched in isolated mode in the
  resulting tree, with the absolute reply file as argv[1]. Exit 0 for success,
  1 for a wrong solution, 2 or higher for infrastructure errors. Catch exceptions
  explicitly since an uncaught Python exception exits 1. Enforce allowed paths,
  regression checks and required behavior independently of model-authored tests.
  Run graders on known bad and known good solutions before using a suite.

Each task runs once per provider, arm and repeat, without retries. The seed
(default 42) shuffles tasks. Order rotates across tasks and repeats. Use a multiple
of the number of arms for balanced repeats. The default budget is 180 seconds per
agent turn plus 30 seconds for startup and cancellation, then 60 seconds for grading.
Provider inference calls within a turn vary. With `--mode ask` (the default) the driver
denies every request, so a command that would wait for the owner does not run. With
`--mode auto` each provider's own reviewer and sandbox decide, which is closer to daily
use and lets both sides run their tests. Compare runs of the same mode only.

Before the scheduled turns, each provider and arm has one unscored turn, saved as
`warm-N.json`. The first request with a new set of tools writes them to the provider's
cache, which costs Claude 40 times what reading them costs. Without a warm-up the arm that
happens to go first pays for that in its score.

Variables of an agent that started the script (`CLAUDE*`, `T3CODE*`, `RINGO_*`) are not
passed on, except the ones that hold the Claude login. Ringo is shown the Claude settings
that Claude itself will read. Other inherited CLI settings can affect results. Keep settings,
effort, versions and machine load stable. Inspect denied actions and actual tool use.

## Reading a run

plan.json freezes order and hashes. Numbered JSON files hold per-turn metrics.
Each matching directory contains the session, logs, reply and binary patch when
available. Check state/native-uses.jsonl for actual do usage. Missing telemetry
is unknown. The script records failed and unknown steps when available. Read
tasks fail on file changes, including new ignored files. Ignored build outputs
are excluded from the patch. Grade before interpreting token or latency differences.

summary.json compares each candidate to baseline separately per provider. Wins
and losses are discordant outcomes. Totals include both correct and incorrect
graded turns. Tokens include cache reads and writes. Calls are counts reported
by Ringo's provider parsers. Both include the turns of helpers that do started. Missing counts are omitted. A reported model differing from the requested ID or the paired arm,
timeout, failed launch or missing grade makes the comparison incomplete and exits
nonzero. Two missing model names are flagged as unreported. Do not draw conclusions
from incomplete runs or unconfirmed models. Inspect each loss, check permission
parity, and use held-out tasks before making a default change.

A comparison without incomplete pairs also has a `cost` object for each arm. It charges
every graded attempt, failures included, to the passes. No passes or missing usage gives
null per-pass estimates. The weights for input, cache reads, cache writes and output are
1 / 0.05 / 2 / 5 input equivalents for claude-sonnet-5-6, with writes at the one-hour
rate, and 250 / 25 / 250 / 1250 credits per million for gpt-6-astra. They are fixed
assumptions for comparing arms on one model. They do not measure invoices or change
runtime billing. Other models, and usage that does not add up to the turn's tokens, get
no weighted estimate. Neither does a comparison where a turn also used another model,
for a subagent, a helper call or one of Ringo's helpers: `usage_models` in each Claude row
lists what its tokens came from, and `usage` has the tokens of each of Ringo's turns.

If the driver itself hangs beyond the extra 30 seconds, scheduling stops. Remaining
pairs count as incomplete. Check for surviving provider processes before restarting.

### Claude opening cache

Rebuild both binaries. Each Claude row records `opening_cache.read` and
`opening_cache.write` in tokens from the first observed main assistant message
with usage. These counts are already included in turn usage. Never add them to
the total. Missing counters produce null. Repeated blocks and helper calls do
not count as new opening requests.

The Claude summary reports measured and unknown pairs among the graded pairs.
Both sides must have both counters to contribute. `zero_read` counts openings
with no reported reuse. `one_sided_reuse` counts pairs with positive reads on
only one side. For pairs where both read cached tokens,
`median_write_delta_when_both_reused` reports the median of candidate writes
minus reference writes in tokens. A positive value means more writes on the
candidate. The median is null without overlap and omitted without measurements.
Review those rows before interpreting a cost difference. Even
positive reads on both sides can cover different amounts of the prompt. No
pairs are removed from pass rates or overall costs. This observes provider
behavior without changing the prompt, permissions or cache settings.

## Compare any two scheduled arms offline

`python3 scripts/bench_outcomes.py "$NEW_OUTPUT" additive strict` on a run
made with `--candidate both` or `all` compares the second arm to the first by provider, requested model and read/write access.
It requires confirmed model identities and complete grades on both sides.
A missing or timed-out turn counts as incomplete and produces a nonzero exit.
Inspect these first: `timeouts` counts them for each arm. `offer_unconfirmed` counts
complete pairs from older runs that did not record which tools were offered. Resource totals cover complete pairs only and include
incorrect answers. Per-pass figures divide those totals by passes in that arm.
Zero passes or missing counts leave the corresponding ratios undefined.
Observed do turns are a lower bound because absent telemetry cannot establish
non-use. Denied turns can indicate unequal permissions, and are left out when a
turn did not report them. This reads private
local results without launching a provider or printing task names.

The report also reads first-job provider events in the saved session. It
counts turns with attempted Claude file/search/shell tools or Codex commands
and file changes, and turns with workbench calls from either trace or usage
records. A mixed turn contributes to both counts. What a Claude subagent does is not
counted as the main turn's. Usage records do not say which of the two called, so for
Claude only the events count. An attempt can be denied.
Tool listings alone do not count. Missing or partial traces can undercount.

`cost` weighs each kind of token by what it costs on the plan, in the units of
[cost-weighted usage](TOKEN-USAGE.md#cost-weighted-usage-w-and-the-ledger). Read it beside the
raw tokens, as the two can disagree: a cached token is cheap to read and dear to write. It is
left out when a model has no known price, a count is missing or Claude used a model that no turn
names, and never compared across providers. Unlike the `cost` in summary.json it prices each of
Ringo's helpers by its own model.
