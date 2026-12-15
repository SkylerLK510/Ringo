# Security policy

[Project home](README.md) · [Contributing](CONTRIBUTING.md)

## Report a vulnerability

Report security problems privately through GitHub's
[private vulnerability reporting](https://github.com/SkylerLK510/Ringo/security/advisories/new).
Do not open a public issue, pull request or discussion for a vulnerability.

Include what an attacker can do, the steps to reproduce it, the Ringo commit or release, your
operating system and the agent CLI versions involved. Redact credentials, personal paths, prompts
and private code. A proof of concept is welcome; please do not test against systems or accounts
that are not yours.

## Supported versions

Ringo ships as a rolling release from `main`, and installed copies update themselves. Fixes land
on `main` and in the next release; older releases are not patched separately.

## Scope

In scope: the `ringo` shell and native runtime (`cli/`), the Python runtime (`ringo.py`, `src/`,
`local_worker/`), the installer (`install.sh`) and the release and update path, including bundle
verification and the boundaries Ringo places around agent tools, sandboxes and credentials.

Out of scope: vulnerabilities in Claude Code, Codex or other agent CLIs themselves. Report those to
their maintainers, and tell us if Ringo's use of them makes the problem worse.
