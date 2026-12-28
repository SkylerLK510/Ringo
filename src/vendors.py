"""Centralized vendor registry shared across check, report, and routing helpers."""
import os

VENDORS = ('claude', 'codex', 'agy', 'grok', 'unknown')

# The reviewer Ringo picks for each author: always a model from another company when one is installed.
OTHER_VENDOR = {
    'claude': ['codex-chatgpt'],
    'codex': ['claude'],
    'agy': ['claude', 'codex-chatgpt'],
    'grok': ['claude', 'codex-chatgpt'],
    'unknown': ['codex-chatgpt', 'claude'],
}

AUTHOR_ENV_VARS = {
    'claude': ('CLAUDECODE',),
    'codex': ('CODEX_SANDBOX', 'CODEX_SANDBOX_NETWORK_DISABLED', 'CODEX_THREAD_ID'),
}

# Constructed from parts so host/scheme/path allowlisting is explicit and auditable.
TRACKER_SPEC = {
    'claude': ('https', 'github.com', '/anthropics/claude-code/issues/new'),
    'codex': ('https', 'github.com', '/openai/codex/issues/new'),
}


def vendor_of(backend):
    """The company behind a review backend, as far as its name says: presets and the claude:/codex: forms."""
    name = backend.split('@', 1)[0]
    if name in ('claude', 'claude-api') or name.startswith('claude:'):
        return 'claude'
    if name in ('codex', 'codex-chatgpt', 'codex-search', 'codex-api', 'openai-plan') or name.startswith(('codex:', 'openai-plan:')):
        return 'codex'
    if name.startswith('ollama:'):
        return 'local'
    return 'unknown'


def program_of(backend, split_command):
    """The program a backend runs, for the preflight check that it is installed."""
    name = backend.split('@', 1)[0]
    if name in ('claude', 'claude-api'):
        return 'claude'
    if name in ('codex', 'codex-chatgpt', 'codex-search', 'codex-api'):
        return 'codex'
    if name == 'openai-plan' or name.startswith('openai-plan:'):
        return 'openai-plan'
    if name.startswith('ollama:'):
        return 'ollama'
    command = backend.split(':', 1)[1] if name.startswith(('claude:', 'codex:')) else backend
    try:
        words = split_command(command)  # Windows keeps backslashes in paths
    except ValueError:
        return None
    return words[0] if words else None


def detect_author(env=None):
    """The agent this command runs under, from the variables each CLI sets for the commands it runs."""
    env = os.environ if env is None else env
    for vendor, keys in AUTHOR_ENV_VARS.items():
        if any(env.get(k) for k in keys):
            return vendor
    return 'unknown'
