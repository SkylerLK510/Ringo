# Work runs and the Design Council

Paths below are in the Ringo checkout. Read `docs/reference/COUNCIL-WORKFLOW.md` before writing a spec: it has
the spec format, every field and the run guide.

## What `work` does

`ringo.py work --spec SPEC.json --out NEW_DIR` revises a declared set of text files: each round makes one writer
call; failed executable checks go straight back to the writer; the first candidate that passes every check gets
one review (Ringo's review plan, on the judge backend), whose findings drive one more revision. The next candidate
that passes the checks is ready for human review, with no second review. Candidates are written to the run folder
and never applied to a source checkout: a person reviews and applies them.

With the skill helper:

```bash
python3 SKILL_DIR/scripts/ringo_skill.py work --spec /PRIVATE/spec.json [-- --planner judge --builders 2]
```

It prints the run's compact JSON line (status, final, report path, rounds, usage); the full report is
`report.json` in the run's `work` folder. Report `review` (the review it answered) with the result.

## Calls

At most `max_rounds + 2`: one writer call per round, one review call, one retry of the review when its reply
fails or has the wrong shape. Writer and judge calls are not retried. Opt-in spec fields add bounded calls:
`candidates` adds k - 1 writer calls in round 1, `protocol_repair` at most one call per round, `spec_tests` one
call, `planner` (or `--planner BACKEND`) one plan call by a strong model for a cheaper writer, and `builders`
(`--builders N`, up to 4) b - 1 more writer calls in round 1 only. `roles` (model and effort per call role),
`protocol: "text"`, `no_regression` and, for documents, `scripts` add none. `max_seconds`, `timeout_s` (soft,
default 120) and `max_cost` bound time and money.

## The Design Council (opt-in only)

Name a council bridge in the spec only when the owner asks for a Council decision. It measured at 7x the tokens of
checks alone with no significant quality gain on code.

- Pick the rubric that fits the artifact: the council's `rubrics/report.json` for documents and reports,
  `artifact_design.json` for visual artifacts.
- Keep the default of 6 samples. 2 samples is a smoke test whose verdicts do not count.
- A passing candidate gets `first_judges` judge calls (3 of the default 6) and the remaining samples only if those
  do not recommend: at most `max_rounds x (1 + samples)` calls. Report `council_judges`.
- The council scores the replies it is given and makes no model calls; Ringo makes the writer and judge calls and
  owns their budget.

Task repair is not evidence that the workflow improved on unseen tasks.
