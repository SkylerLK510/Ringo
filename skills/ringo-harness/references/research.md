# Research runs

Paths below are in the Ringo checkout; the full guide is `docs/reference/RESEARCH-ROLE.md`.

`ringo.py research` answers a brief from web sources that Ringo checks itself: one search-enabled call
(`codex-search`) finds sources, code verifies them at no token cost, and one tool-free call writes a report from
the verified evidence only. It is new and unmeasured: do not claim it beats a hand-sourced answer.

```bash
python3 SKILL_DIR/scripts/ringo_skill.py research --brief /PRIVATE/brief.md [-- --backend claude]
```

- The brief is sent to a web search. A brief that looks private (file paths, code blocks, credentials, email
  addresses, a CONFIDENTIAL-style marker) is refused unless `--allow-private-search` is passed after `--`; pass it
  only when the owner agreed to send that text to a search provider.
- At most two calls, no retry, no repair and no probe call: `--timeout` (default 600) is a hard limit per call. A
  quota refusal or any failed call ends the job and no other backend is tried.
- The write call's backend is `codex-chatgpt` by default (`claude` and `ollama:MODEL` also work). Codex must be
  installed with web search support, or research is reported unavailable.
- Inside the Ringo shell (`RINGO_CHILD` set) research is not available to agents.
