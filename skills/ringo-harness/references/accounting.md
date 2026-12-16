# Reporting usage

Paths below are in the Ringo checkout; field definitions are in `docs/reference/TOKEN-USAGE.md`.

- Tokens are the default efficiency measure: uncached input, cache-read input, cache-write input, output, and
  their reported total. The helper's `tokens` object carries them; `reasoning_output`, when present in the trace
  summary, is already inside output.
- Mark totals partial when any attempt lacks usage (`untokened_calls > 0`) or a call did not finish. Unavailable
  tokens are unknown, not zero.
- Do not estimate or lead with dollar costs unless the owner asks or an explicit monetary budget requires them. The
  owner has set no monetary spending cap. If you do report money, `unpriced_calls > 0` means the cost is unknown,
  not zero.
- The goal is lower whole-task token use than the same agent working alone, at the same or better quality. A
  whole-task count includes the outer agent, Ringo and Council calls, retries, failures and corrections; Ringo's
  own counts alone are partial system coverage. `task-report.json` in the trace is Ringo's side of that account.
- Do not invent limits or claim savings without a matched comparison. Honor any explicit limits the owner gives,
  and preserve protected evaluation gates.
