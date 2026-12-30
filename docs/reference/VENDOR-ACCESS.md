# Vendor Access & Credential Mechanisms

This document describes factually how Ringo invokes each coding agent, which credential mechanism is used, and where each vendor publishes its own terms and documentation. Ringo does not make legal determinations on your behalf; consult the linked vendor policies for your plan and organization.

## Agent Matrix

| Agent | Vendor | Invocation Mode | Credential Mechanism | Official Documentation |
|---|---|---|---|---|
| `claude` | Anthropic | Official vendor CLI subprocess (`claude`) | Vendor CLI interactive subscription login in shell turns (API keys stripped); eval harness (`src/turnrun_native.py certify`) takes the subscription token or an API key from a `0600` `--token-file`, or the key in `ANTHROPIC_API_KEY` only with `--api-key-from-env`, and records `payer` (`api_key`, `oauth`, `local`, `unknown`) | [Using Claude Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan), [Claude Code legal & compliance](https://code.claude.com/docs/en/legal-and-compliance) |
| `codex` | OpenAI | Official vendor CLI subprocess (`codex`) | Vendor CLI interactive ChatGPT login (API keys stripped from shell turns) | [Using Codex with your ChatGPT plan](https://help.openai.com/en/articles/11369540-using-codex-with-your-chatgpt-plan), [OpenAI Terms of Use](https://openai.com/policies/row-terms-of-use/), [OpenAI Service Terms](https://openai.com/policies/service-terms/) |
| `agy` | Google | Official vendor CLI subprocess (`agy`) | Vendor CLI interactive Google login | [Antigravity Terms](https://antigravity.google/terms/), [Headless CLI docs](https://antigravity.google/docs/cli/headless/), [ACP docs](https://antigravity.google/docs/cli/acp/) |
| `ollama` | Local | Local HTTP to user-run Ollama server (`127.0.0.1`) | None (local weights; no external vendor account or billing) | Local user-managed server |

## Vendor Terms in Brief

These are short summaries for orientation; the linked vendor pages are what count.

- **Anthropic:** third-party apps may not use Claude subscription logins. Programmatic use of a Claude plan goes through the Agent SDK, whose separate monthly credit covers it since 2026-06-15 ([Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)). Ringo runs the official `claude` CLI, which signs in itself; Ringo never reads or forwards that login in shell turns.
- **OpenAI:** open-source apps may use a ChatGPT plan through Sign in with ChatGPT, registered per app, with per-app usage caps ([Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source/sign-in.md)). Ringo's `openai-plan` reviewer uses it; `codex` turns run the official CLI on its own ChatGPT login.
- **Google:** Antigravity terms section 6 allow the unmodified `agy` CLI through its headless mode or ACP; reusing its tokens or proxying them is not allowed ([Antigravity Terms](https://antigravity.google/terms/)). Ringo only runs `agy` itself.

## Runtime Surfaces

| Surface | Entry Point | Vendor Interaction & Credential Handling |
|---|---|---|
| `ask_agent` | `ringo ask-server` | Read-only MCP peer ask; invokes the peer agent's official CLI subprocess with parent API keys stripped. |
| `gateway` | `ringo tools [--mcp]` | Local read-only task and evidence JSON-RPC server; zero vendor calls and zero credentials. |
| `review_pipeline` | `ringo review\|design\|work\|check` | Cross-vendor CLI subprocesses via native/Python harness; strips parent API keys by default. |
| `eval_harness` | `src/turnrun_native.py` / `src/turnrun_codex.py` | Containerized eval broker; the Claude broker uses a `0600` token or key file, or `ANTHROPIC_API_KEY` only with `--api-key-from-env`, and records `payer`. |
| `local_worker` | `ringo local-worker` | Local HTTP to user-run Ollama server (`127.0.0.1`); no vendor cloud account or external billing. |

## What Ringo Does and Does Not Do

- **Environment hygiene**: In interactive shell turns, Ringo strips API-key and endpoint-override variables (`*_API_KEY`, `*_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, etc.) so interactive turns stay on your vendor CLI login rather than silently billing an API key.
- **No private HTTP usage endpoints**: Ringo does not call vendors' private HTTP usage endpoints (such as private OAuth/backend usage APIs) or agy's usage command. A static regression test (`tests/test_compliance_check.py`) fails if one appears.
- **CLI-level plan/limit probes (`ringo doctor --limits`, `/usage`)**: Only when asked, Ringo reads plan windows through the installed vendor CLIs' own local stdio RPCs (`claude` headless `get_usage` control request and `codex app-server` `account/rateLimits/read`), with zero model calls. The vendors do not document these RPCs as public APIs, so `ringo doctor --compliance` reports them as used on demand. Decide whether they fit your plan's terms; they may change across CLI updates.
- **Codex login copies**: every Codex child Ringo starts (shell turns' review calls, the pipelines, `ask_agent` peers) runs in a private `CODEX_HOME` holding a copy of your `auth.json` (`cli/src/rt/backends.rs`, `codex_home`), so it cannot load your global instructions or skills; a login the call refreshes is written back to your `auth.json`. The isolated Codex eval broker (`src/turnrun_codex.py`) copies the user-supplied `auth.json` into the disposable container's private `/tmp`. Verify that this matches your organization's OpenAI terms before running live containerized Codex evals.
- **No same-vendor multi-account pooling**: Ringo never spreads work over accounts. It refuses to add an agent that signs in to a vendor from a different account folder (`CODEX_HOME=` / `CLAUDE_CONFIG_DIR=` in its command) than another agent of that vendor, and `ringo doctor --compliance` exits non-zero if such agents are configured or a pooling/rotation variable (`*ACCOUNT_POOL*`, `*TOKEN_POOL*`, ...) is set. One `CODEX_HOME` or `CLAUDE_CONFIG_DIR` for your single login is fine.
- **Accounts you keep apart**: Ringo's window can hold another Claude or Codex account of yours, such as one for work
  (`"account"` in `agents.json`). The vendor's own CLI signs it in, in a private folder of its own below Ringo's state
  folder. You choose it for a thread. Ringo never moves work to or from it by itself, does not offer it when a limit
  runs out, never sends it an API key chosen for the other account, and lets no other agent ask it. Whether you may
  have two accounts is between you and the vendor: read its terms.
- **Inspecting locally**: Run `ringo doctor --compliance` (or `ringo doctor --compliance --json`) at any time with zero model calls.
