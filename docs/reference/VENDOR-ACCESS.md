# Vendor Access & Credential Mechanisms

This document describes factually how Ringo invokes each coding agent, which credential mechanism is used, and where each vendor publishes its own terms and documentation. Ringo does not make legal determinations on your behalf; consult the linked vendor policies for your plan and organization.

## Agent Matrix

| Agent | Vendor | Invocation Mode | Credential Mechanism | Official Documentation |
|---|---|---|---|---|
| `claude` | Anthropic | Official vendor CLI subprocess (`claude`) | Vendor CLI interactive subscription login in shell turns (API keys stripped); eval harness (`src/turnrun_native.py`) also supports `ANTHROPIC_API_KEY` and records `payer` (`api_key`, `oauth`, `local`, `unknown`) | [Using Claude Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan), [Claude Code legal & compliance](https://code.claude.com/docs/en/legal-and-compliance) |
| `codex` | OpenAI | Official vendor CLI subprocess (`codex`) | Vendor CLI interactive ChatGPT login (API keys stripped from shell turns) | [Using Codex with your ChatGPT plan](https://help.openai.com/en/articles/11369540-using-codex-with-your-chatgpt-plan), [OpenAI Terms of Use](https://openai.com/policies/row-terms-of-use/), [OpenAI Service Terms](https://openai.com/policies/service-terms/) |
| `agy` | Google | Official vendor CLI subprocess (`agy`) | Vendor CLI interactive Google login | [Antigravity Terms](https://antigravity.google/terms/), [Headless CLI docs](https://antigravity.google/docs/cli/headless/), [ACP docs](https://antigravity.google/docs/cli/acp/) |
| `ollama` | Local | Local HTTP to user-run Ollama server (`127.0.0.1`) | None (local weights; no external vendor account or billing) | Local user-managed server |

## Runtime Surfaces

| Surface | Entry Point | Vendor Interaction & Credential Handling |
|---|---|---|
| `ask_agent` | `ringo ask-server` | Read-only MCP peer ask; invokes the peer agent's official CLI subprocess with parent API keys stripped. |
| `gateway` | `ringo tools [--mcp]` | Local read-only task and evidence JSON-RPC server; zero vendor calls and zero credentials. |
| `review_pipeline` | `ringo review\|design\|work\|check` | Cross-vendor CLI subprocesses via native/Python harness; strips parent API keys by default. |
| `eval_harness` | `src/turnrun_native.py` / `src/turnrun_codex.py` | Containerized eval broker; Claude broker accepts `ANTHROPIC_API_KEY` or `0600` OAuth token and records `payer`. |
| `local_worker` | `ringo local-worker` | Local HTTP to user-run Ollama server (`127.0.0.1`); no vendor cloud account or external billing. |

## What Ringo Does and Does Not Do

- **Environment hygiene**: In interactive shell turns, Ringo strips API-key and endpoint-override variables (`*_API_KEY`, `*_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`, etc.) so interactive turns stay on your vendor CLI login rather than silently billing an API key.
- **No undocumented direct HTTP usage endpoints**: Ringo does not call undocumented private HTTP usage endpoints (such as private OAuth/backend usage APIs or `agy usage`). This is enforced by an automated static regression test (`tests/test_compliance_check.py`).
- **CLI-level plan/limit probes (`ringo doctor --limits`, `/usage`)**: When explicitly requested, Ringo queries plan windows through the installed vendor CLIs' own local stdio RPCs (`claude` headless `get_usage` control request and `codex app-server` `account/rateLimits/read`), with zero model calls. These CLI-internal RPCs are not separately documented as stable public APIs and may change across vendor CLI updates.
- **Eval container Codex `auth.json` copy**: The isolated Codex eval broker (`src/turnrun_codex.py`) copies the user-supplied `auth.json` into the disposable container's private `/tmp` directory to authenticate the containerized `codex` CLI; verify that this matches your organization's OpenAI terms before running live containerized Codex evals.
- **No same-vendor multi-account pooling**: `ringo doctor --compliance` checks configured adapters and multi-home / pooling environment variables (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `*ACCOUNT_POOL*`, etc.) and exits non-zero if same-vendor pooling is detected.
- **Inspecting locally**: Run `ringo doctor --compliance` (or `ringo doctor --compliance --json`) at any time with zero model calls.
