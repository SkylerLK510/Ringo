# Evaluating pipeline changes, improvement campaigns and releases

Paths below are in the Ringo checkout; run these from it. None of this is routine: start it only when the owner
asks, and state the budget first.

## Evaluating a pipeline change

Only `evaluate.py` can say a change is better, and only through its guardrails:

```bash
python3 src/evaluate.py split  --store STORE                   # repository groups -> dev / validation / test
python3 src/evaluate.py freeze --store STORE --spec SPEC.json  # preregisters; prints the digest
python3 src/evaluate.py run    --store STORE --digest D
python3 src/evaluate.py grade  --store STORE --digest D
python3 src/evaluate.py decide --store STORE --digest D        # exit 0 pass, 1 fail or inconclusive
```

- Tune on **dev** only. **Validation** has a capped number of submissions across campaigns sharing validation
  cases. The improver receives only pass / fail / inconclusive. The **test** split is sealed: one decision, then its
  cases are retired.
- Every decision is **advisory**: a person adopts a change, and only after a sealed-test pass. Every budgeted
  experiment needs `unpriced_call_usd` in its spec. Codex and unknown custom capabilities require explicit
  `allow_tool_backends: true`; this acknowledges file-access risk and does not isolate the backend.
- Evaluation uses review plans, requires `min_groups >= 10`, and measures recall per case as the fraction of
  known defects found. Every grade must cover exactly its reviews and include `found` and `invalid`; optional
  diagnostic buckets may be omitted. A failed grade stays failed; rerunning `grade` cannot grant extra attempts.
- Never prepopulate review, blind-key or grade files: model results need their original ledger seals. Changed
  canary maps invalidate preregistration. The ReviewBench importer skips entire non-text cases and unsupported
  gold locations (line breaks or backticks), recording them in the import ledger's `skipped` list.
- The cost gates are in dollars. To hold a candidate to a token limit as well, set `max_token_ratio` in the spec
  or campaign (`1.0`: no more tokens per review than the comparator); it is off unless set, and unknown tokens are
  inconclusive.
- Never describe a dev score, a single case, or any decision short of a sealed-test pass as proof that a change
  works.
- An unfinished experiment cannot be scored or decided. If inputs drift, use
  `python3 src/evaluate.py void --store STORE --digest D --reason TEXT`; this conservatively retires its original
  test cases and spends alpha. Store roots are 0700.

`docs/reference/HARNESS.md` has the import and trust steps and the full rules.

## Improvement campaigns

`python3 src/improve.py --store STORE --campaign CAMPAIGN.json --workspace DIR` proposes one change at a time,
screens it, tries it on dev, and submits each candidate that clears dev to validation; the first validation pass
ends the campaign. Its finalist still needs a sealed-test pass before anyone adopts it.

- Campaigns cost real money: state the budget (`budget_usd`) to the owner before starting one.
- Use a new campaign name and a new or empty workspace. A name can start only once per store; interrupted
  campaigns cannot be resumed. The traces and charge logs retain spending, and an interrupted paid attempt has
  unknown cost.
- The budget stops new calls after it is reached; the last call can exceed the remaining amount. Campaign price
  declarations are required before spending; the next experiment is estimated from measured spending and reserves
  grading cost.

## Releases

Running the checkout's `ringo.py` selects an explicitly activated local release before runtime imports. Each run
records its release or dirty-checkout identity and effective plan; in-flight runs stay pinned. Management commands
are `python3 ringo.py release ...` (`docs/reference/RELEASES.md`).

- Staging and preview do not activate a release.
- Do not accept uncertain latency on the owner's behalf: activation requires their explicit decision and
  rationale, and clear slowdowns block it.
- RRSI candidate activation additionally requires an existing sealed-test pass and human adoption.
- These release checks do not replace the protected evaluator.
