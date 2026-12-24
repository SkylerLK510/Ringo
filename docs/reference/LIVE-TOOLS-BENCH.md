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
Ringo native tools. Strict requests exclusive mode. Additive keeps provider tools
available alongside do. Use `--candidate both` for these three. Use `--candidate all`
to include a fourth arm, choice, which adds guidance to the additive tool description.
The choice-vs-additive summary uses only matched tasks and repeats. Claude
also regains its native file tools in choice, so that contrast measures both changes.
Rebuild the example and binary together. An unconfirmed tool offer is incomplete.
An offer confirms launch configuration, not successful use. Use
`--candidate choice` for just baseline and choice. Baseline still uses the Ringo
session launcher. Inspect provider settings for suppressed tools before attributing
differences to guidance. A provider-specific
replacement would require a separate implementation.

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
Provider inference calls within a turn vary. Ask mode denies interactive requests.
Inherited CLI settings and provider caches can affect results. Keep settings,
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
by Ringo's provider parsers. Missing counts are omitted. A reported model differing from the requested ID or the paired arm,
timeout, failed launch or missing grade makes the comparison incomplete and exits
nonzero. Two missing model names are flagged as unreported. Do not draw conclusions
from incomplete runs or unconfirmed models. Inspect each loss, check permission
parity, and use held-out tasks before making a default change.

If the driver itself hangs beyond the extra 30 seconds, scheduling stops. Remaining
pairs count as incomplete. Check for surviving provider processes before restarting.

### Two choice builds

Use `--candidate choice --build REF --choice-build NEW` to compare two binary
directories with both tool families available. Each repeat schedules four fresh
sessions per task and provider. A seed picks the first leader. Adjacent tasks alternate leaders and each task
switches leader on successive repeats. Each pair is followed by its reverse.
Use even repeats to balance positions per task. The plan pins both sets of binaries. Inspect first.json and repeat.json
alongside summary.json and the individual cache_read and cache_write fields.
First and repeat describe order only. Provider caches can already be warm or can
expire between requests. Do not infer a cold cache from a fresh session.
Dry runs print the exact turn budget before any live execution.
