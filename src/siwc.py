"""Sign in with ChatGPT (SIWC) OAuth PKCE login and OpenAI Responses API review backend.

Implements:
- `ringo login openai` with dynamic agent registration (`client_id=dynamic_agent_client`),
  persistent `ext_agent_host_id` JWK thumbprint URI, strict `127.0.0.1` loopback `/auth/callback`
  redirect, PKCE S256 + state + nonce, and 0600 token storage outside any repo.
- `openai-plan` review backend calling OpenAI Responses API with `store: false`, `stream: true`,
  terminal `response.completed`, and clean non-retrying stop on
  `subscription_sharing_usage_limit_exceeded` (HTTP 429 or `response.failed`).
"""
import argparse
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import webbrowser

import backends
import ledger

_HTTPS = 'https://'
_HTTP = 'http://'
ISSUER = _HTTPS + 'auth.openai.com'
AUTH_URL = ISSUER + '/api/accounts/authorize'
TOKEN_URL = ISSUER + '/api/accounts/oauth/token'
JWKS_URL = ISSUER + '/.well-known/jwks.json'
RESOURCE = _HTTPS + 'api.openai.com/v1'
RESPONSES_URL = RESOURCE + '/responses'
SCOPES = 'openid profile email offline_access resource.invoke chatgpt.tokens.use.direct'
SHARING_SCOPE = 'chatgpt.tokens.use.direct'
DYNAMIC_CLIENT_ID = 'dynamic_agent_client'
LIMIT_EXCEEDED_CODE = 'subscription_sharing_usage_limit_exceeded'


class SiwcError(backends.JudgeError):
    """Error during SIWC authentication or Responses API invocation."""


class SharingLimitExceeded(SiwcError):
    """ChatGPT subscription-sharing usage limit reached; stop cleanly without fallback or retry."""

    def __init__(self, message='ChatGPT subscription sharing usage limit exceeded; stop cleanly without fallback'):
        super().__init__(message, fatal=True)


def siwc_dir(state_dir=None):
    root = Path(state_dir) if state_dir else ledger.state_root()
    return root / 'siwc'


def host_path(state_dir=None):
    return siwc_dir(state_dir) / 'host.json'


def token_path(state_dir=None):
    return siwc_dir(state_dir) / 'tokens.json'


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b'=').decode('ascii')


_MAX_PRIVATE_JSON_BYTES = 262_144
_MAX_HTTP_JSON_BYTES = 1 << 20
_MAX_HTTP_ERR_BYTES = 4096
_MAX_SSE_BYTES = 8 << 20


def _write_private_json(path: Path, payload: dict):
    """Write JSON atomically with mode 0600 inside a 0700 directory; refuse symlinks."""
    if path.parent.is_symlink() or path.is_symlink():
        raise SiwcError(f'{path} must not be a symlink', fatal=True)
    backends.private_directory(path.parent, create=True, mode=0o700, parents=True, exist_ok=True)
    if path.parent.is_symlink():
        raise SiwcError(f'{path.parent} must not be a symlink', fatal=True)
    if os.name != 'nt':
        os.chmod(path.parent, 0o700)
    tmp = path.with_name(f'.{path.name}.{os.getpid()}.{secrets.token_hex(6)}.tmp')
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, 'O_NOFOLLOW', 0), 0o600)
    try:
        with os.fdopen(fd, 'w', encoding='utf-8') as f:
            json.dump(payload, f, indent=2)
            f.write('\n')
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        try:
            tmp.unlink()
        except OSError:
            pass
        raise


def _read_private_json(path: Path):
    if path.parent.is_symlink() or path.is_symlink():
        raise SiwcError(f'{path} must not be a symlink', fatal=True)
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    try:
        fd = os.open(path, flags)
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise SiwcError(f'cannot open {path}: {exc}', fatal=True) from None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise SiwcError(f'{path} must be a regular file', fatal=True)
        if info.st_size > _MAX_PRIVATE_JSON_BYTES:
            raise SiwcError(f'{path} exceeds max size', fatal=True)
        if os.name != 'nt' and (info.st_mode & 0o077):
            raise SiwcError(f'{path} permissions are too open; expected mode 0600', fatal=True)
        with os.fdopen(fd, 'r', encoding='utf-8') as f:
            fd = -1
            return json.loads(f.read(_MAX_PRIVATE_JSON_BYTES + 1))
    finally:
        if fd >= 0:
            os.close(fd)


def ensure_host_id(state_dir=None) -> str:
    """Return persistent `ext_agent_host_id` (`urn:ietf:params:oauth:jwk-thumbprint:sha-256:...`)."""
    p = host_path(state_dir)
    existing = _read_private_json(p)
    if isinstance(existing, dict) and isinstance(existing.get('ext_agent_host_id'), str):
        return existing['ext_agent_host_id']
    raw_key = secrets.token_bytes(32)
    canonical_jwk = json.dumps({'k': _b64url(raw_key), 'kty': 'oct'}, separators=(',', ':'), sort_keys=True)
    thumbprint = _b64url(hashlib.sha256(canonical_jwk.encode('utf-8')).digest())
    host_id = f'urn:ietf:params:oauth:jwk-thumbprint:sha-256:{thumbprint}'
    _write_private_json(p, {'ext_agent_host_id': host_id, 'created_at': int(time.time())})
    return host_id


def pkce_pair():
    """Return `(code_verifier, code_challenge)` using PKCE S256."""
    verifier = _b64url(secrets.token_bytes(32))
    challenge = _b64url(hashlib.sha256(verifier.encode('ascii')).digest())
    return verifier, challenge


def loopback_redirect_uri(port: int) -> str:
    if not isinstance(port, int) or isinstance(port, bool) or not (1 <= port <= 65535):
        raise ValueError('loopback port must be an integer between 1 and 65535')
    return f'{_HTTP}127.0.0.1:{port}/auth/callback'


NO_MODEL = ('openai-plan has no model to use: name one with `--reviewer openai-plan:MODEL`, '
            'set RINGO_OPENAI_PLAN_MODEL, or set `model` in your Codex config.toml')


def codex_config_model(env=None) -> str | None:
    """The `model` set at the top of the owner's Codex config.toml ($CODEX_HOME, else ~/.codex), or None."""
    env = os.environ if env is None else env
    home = Path(env.get('CODEX_HOME') or Path(env.get('HOME') or Path.home()) / '.codex')
    try:
        import tomllib
        with open(home / 'config.toml', 'rb') as fh:
            data = tomllib.load(fh)
    except (OSError, ValueError, ImportError):
        return None
    model = data.get('model')
    return model.strip() if isinstance(model, str) and model.strip() else None


def default_model(env=None) -> str | None:
    """The openai-plan model when none is named: RINGO_OPENAI_PLAN_MODEL, else the model in the owner's Codex
    config. No model is forced: with neither, None, and the call stops with NO_MODEL before any request."""
    env = os.environ if env is None else env
    return (env.get('RINGO_OPENAI_PLAN_MODEL') or '').strip() or codex_config_model(env)


def build_authorize_url(*, port: int, host_id: str, code_challenge: str, state: str, nonce: str,
                        agent_name_hint: str = 'Ringo', client_id: str | None = None) -> str:
    params = {
        'response_type': 'code',
        'client_id': client_id or DYNAMIC_CLIENT_ID,
        'redirect_uri': loopback_redirect_uri(port),
        'scope': SCOPES,
        'code_challenge': code_challenge,
        'code_challenge_method': 'S256',
        'state': state,
        'nonce': nonce,
        'resource': RESOURCE,
        'ext_agent_host_id': host_id,
    }
    if not client_id:  # only a first registration names the agent; reauthorization with an issued id omits it
        params['agent_name_hint'] = agent_name_hint
    return f'{AUTH_URL}?{urllib.parse.urlencode(params)}'


def parse_callback_query(query: str, expected_state: str, *, fallback_client_id: str | None = None):
    """Validate OAuth loopback callback query; return `(code, issued_client_id)`."""
    params = urllib.parse.parse_qs(query, keep_blank_values=False)
    for key, values in params.items():
        if len(values) > 1:
            raise SiwcError(f'OAuth callback has duplicate parameter: {key}', fatal=True)
    state = params.get('state', [None])[0]
    if not state or not secrets.compare_digest(state, expected_state):
        raise SiwcError('OAuth callback state mismatch', fatal=True)
    if 'error' in params:
        err = params['error'][0]
        desc = params.get('error_description', [''])[0]
        raise SiwcError(f'authorization denied: {err}' + (f' ({desc})' if desc else ''), fatal=True)
    code = params.get('code', [None])[0]
    issued = params.get('client_id', [None])[0]
    if issued and fallback_client_id and not secrets.compare_digest(issued, fallback_client_id):
        # Reauthorizing a saved registration must not swap it for another one (OpenAI's sign-in guide).
        raise SiwcError('OAuth callback returned a different client_id than the saved registration; '
                        'run `ringo login openai --new-client` to register again', fatal=True)
    client_id = issued or fallback_client_id
    if not code or not client_id:
        raise SiwcError('OAuth callback missing code or issued client_id', fatal=True)
    return code, client_id


def _b64url_decode_json(segment: str, label: str) -> dict:
    padded = segment + '=' * (-len(segment) % 4)
    try:
        raw = base64.urlsafe_b64decode(padded.encode('ascii'))
        obj = json.loads(raw.decode('utf-8'))
    except (ValueError, UnicodeDecodeError) as exc:
        raise SiwcError(f'invalid id_token {label}: {exc}', fatal=True) from None
    if not isinstance(obj, dict):
        raise SiwcError(f'id_token {label} must be a JSON object', fatal=True)
    return obj


_SHA256_DIGEST_INFO = bytes.fromhex('3031300d060960864801650304020105000420')


def fetch_jwks(opener=urllib.request.urlopen) -> list:
    """OpenAI's published signing keys for ID tokens."""
    req = urllib.request.Request(JWKS_URL, method='GET', headers={'Accept': 'application/json'})
    try:
        with opener(req, timeout=30) as resp:
            data = json.loads(resp.read(_MAX_HTTP_JSON_BYTES).decode('utf-8'))
    except urllib.error.HTTPError as exc:
        exc.close()
        raise SiwcError(f'could not fetch OpenAI signing keys (HTTP {exc.code})', fatal=True) from None
    except (OSError, ValueError) as exc:
        raise SiwcError(f'could not fetch OpenAI signing keys: {exc}', fatal=True) from None
    keys = data.get('keys') if isinstance(data, dict) else None
    if not isinstance(keys, list) or not keys:
        raise SiwcError('OpenAI signing keys response has no keys', fatal=True)
    return [k for k in keys if isinstance(k, dict)]


def _b64url_int(value) -> int:
    if not isinstance(value, str) or not value:
        raise ValueError('missing key parameter')
    return int.from_bytes(base64.urlsafe_b64decode(value + '=' * (-len(value) % 4)), 'big')


def verify_id_token_signature(id_token: str, jwks: list) -> None:
    """Verify an RS256 compact JWS against the JWKS (RSASSA-PKCS1-v1_5 with SHA-256, keys of 2048 bits or more).

    Verification needs only the public key, so plain integer arithmetic is enough and no crypto package is needed.
    """
    parts = id_token.split('.')
    if len(parts) != 3 or not all(parts):
        raise SiwcError('id_token is not a valid compact JWS', fatal=True)
    header = _b64url_decode_json(parts[0], 'header')
    if header.get('alg') != 'RS256':
        raise SiwcError(f"id_token alg {header.get('alg')!r} is not RS256", fatal=True)
    kid = header.get('kid')
    candidates = [k for k in jwks if k.get('kty') == 'RSA' and k.get('use', 'sig') == 'sig'
                  and k.get('alg', 'RS256') == 'RS256' and (kid is None or k.get('kid') == kid)]
    if not candidates:
        raise SiwcError('no OpenAI signing key matches the id_token', fatal=True)
    try:
        sig = base64.urlsafe_b64decode(parts[2] + '=' * (-len(parts[2]) % 4))
    except ValueError:
        raise SiwcError('id_token signature is not base64url', fatal=True) from None
    digest = hashlib.sha256(f'{parts[0]}.{parts[1]}'.encode('ascii')).digest()
    for key in candidates:
        try:
            n, e = _b64url_int(key.get('n')), _b64url_int(key.get('e'))
        except ValueError:
            continue
        size = (n.bit_length() + 7) // 8
        if n.bit_length() < 2048 or e < 3 or len(sig) != size or int.from_bytes(sig, 'big') >= n:
            continue
        decoded = pow(int.from_bytes(sig, 'big'), e, n).to_bytes(size, 'big')
        tail = _SHA256_DIGEST_INFO + digest
        expected = b'\x00\x01' + b'\xff' * (size - len(tail) - 3) + b'\x00' + tail
        if secrets.compare_digest(decoded, expected):
            return
    raise SiwcError('id_token signature does not verify against OpenAI signing keys', fatal=True)


def validate_id_token(id_token: str, *, client_id: str, jwks: list, expected_nonce: str | None = None,
                      expected_sub: str | None = None, now: float | None = None) -> dict:
    """Validate an OIDC ID token from TOKEN_URL as OpenAI's sign-in guide requires.

    Checks the RS256 signature against OpenAI's JWKS, then issuer, audience, expiry (with 60s skew),
    non-empty `sub`, `nonce` (when provided), and `sub` continuity (when provided).
    """
    if not isinstance(id_token, str):
        raise SiwcError('id_token must be a string', fatal=True)
    parts = id_token.split('.')
    if len(parts) != 3 or not all(parts):
        raise SiwcError('id_token is not a valid compact JWS', fatal=True)
    verify_id_token_signature(id_token, jwks)
    claims = _b64url_decode_json(parts[1], 'payload')

    iss = str(claims.get('iss') or '').rstrip('/')
    if iss != ISSUER.rstrip('/'):
        raise SiwcError(f'id_token issuer mismatch: {iss!r}', fatal=True)

    aud = claims.get('aud')
    aud_ok = (aud == client_id) or (isinstance(aud, list) and client_id in aud)
    if not aud_ok:
        raise SiwcError('id_token audience mismatch', fatal=True)

    exp = claims.get('exp')
    current = time.time() if now is None else now
    if not isinstance(exp, (int, float)) or isinstance(exp, bool) or exp <= current - 60:
        raise SiwcError('id_token is expired or missing exp', fatal=True)

    sub = claims.get('sub')
    if not isinstance(sub, str) or not sub.strip():
        raise SiwcError('id_token missing subject (sub)', fatal=True)
    if expected_sub is not None and not secrets.compare_digest(sub, expected_sub):
        raise SiwcError('id_token is for a different ChatGPT account than the saved one; run '
                        '`ringo login openai --new-client` to sign in with another account', fatal=True)

    if expected_nonce is not None:
        got_nonce = claims.get('nonce')
        if not isinstance(got_nonce, str) or not secrets.compare_digest(got_nonce, expected_nonce):
            raise SiwcError('id_token nonce mismatch', fatal=True)

    return claims


def sharing_granted(scope_str) -> bool:
    """Derive subscription-sharing flag strictly from granted `chatgpt.tokens.use.direct` scope."""
    if not isinstance(scope_str, str):
        return False
    return SHARING_SCOPE in scope_str.split()


def save_pending_client(client_id: str, state_dir=None):
    """Record issued `pending_client_id` without overwriting an existing active `client_id`."""
    p = token_path(state_dir)
    current = _read_private_json(p) or {}
    if not isinstance(current, dict):
        current = {}
    current['pending_client_id'] = client_id
    current['updated_at'] = int(time.time())
    _write_private_json(p, current)


def exchange_code(*, code: str, client_id: str, code_verifier: str, redirect_uri: str,
                  expected_nonce: str | None = None, expected_sub: str | None = None, state_dir=None,
                  opener=urllib.request.urlopen):
    """Record pending client_id, exchange authorization code for tokens, validate id_token, and persist."""
    save_pending_client(client_id, state_dir=state_dir)
    body = urllib.parse.urlencode({
        'grant_type': 'authorization_code',
        'code': code,
        'client_id': client_id,
        'code_verifier': code_verifier,
        'redirect_uri': redirect_uri,
        'resource': RESOURCE,
    }).encode('utf-8')
    req = urllib.request.Request(
        TOKEN_URL,
        data=body,
        method='POST',
        headers={'Content-Type': 'application/x-www-form-urlencoded', 'Accept': 'application/json'},
    )
    try:
        with opener(req, timeout=30) as resp:
            data = json.loads(resp.read(_MAX_HTTP_JSON_BYTES).decode('utf-8'))
    except urllib.error.HTTPError as exc:
        with exc:
            detail = exc.read(_MAX_HTTP_ERR_BYTES).decode('utf-8', 'replace')[:300]
        raise SiwcError(f'token exchange failed (HTTP {exc.code}): {detail}', fatal=True) from None
    except (OSError, ValueError) as exc:
        raise SiwcError(f'token exchange failed: {exc}', fatal=True) from None

    sub = None
    id_token = data.get('id_token')
    if expected_nonce is not None and not id_token:
        raise SiwcError('token response missing id_token required to verify nonce', fatal=True)
    if id_token:
        claims = validate_id_token(id_token, client_id=client_id, jwks=fetch_jwks(opener),
                                   expected_nonce=expected_nonce, expected_sub=expected_sub)
        sub = claims['sub']
    return _persist_token_response(client_id, data, sub=sub, state_dir=state_dir)


def _persist_token_response(client_id: str, data: dict, *, prior_refresh=None, sub=None, state_dir=None):
    access = data.get('access_token')
    if not isinstance(access, str) or not access:
        raise SiwcError('token response missing access_token', fatal=True)
    refresh = data.get('refresh_token') or prior_refresh
    expires_in = data.get('expires_in', 3600)
    try:
        expires_in = int(expires_in)
    except (TypeError, ValueError):
        expires_in = 3600
    scope = data.get('scope') if isinstance(data.get('scope'), str) else ''
    record = {
        'client_id': client_id,
        'access_token': access,
        'refresh_token': refresh,
        'expires_at': int(time.time()) + max(0, expires_in),
        'scope': scope,
        'sharing': sharing_granted(scope),
        'updated_at': int(time.time()),
    }
    if sub:
        record['sub'] = sub
    _write_private_json(token_path(state_dir), record)
    return record


def refresh_tokens(record: dict, *, state_dir=None, opener=urllib.request.urlopen):
    """Refresh SIWC tokens: omit `scope`, pass `resource` and issued `client_id`, rotate refresh token."""
    client_id = record.get('client_id')
    refresh_token = record.get('refresh_token')
    if not client_id or not refresh_token:
        raise SiwcError('cannot refresh SIWC session: missing client_id or refresh_token; run `ringo login openai`',
                        fatal=True)
    body = urllib.parse.urlencode({
        'grant_type': 'refresh_token',
        'refresh_token': refresh_token,
        'client_id': client_id,
        'resource': RESOURCE,
    }).encode('utf-8')
    req = urllib.request.Request(
        TOKEN_URL,
        data=body,
        method='POST',
        headers={'Content-Type': 'application/x-www-form-urlencoded', 'Accept': 'application/json'},
    )
    try:
        with opener(req, timeout=30) as resp:
            data = json.loads(resp.read(_MAX_HTTP_JSON_BYTES).decode('utf-8'))
    except urllib.error.HTTPError as exc:
        with exc:
            detail = exc.read(_MAX_HTTP_ERR_BYTES).decode('utf-8', 'replace')[:300]
        raise SiwcError(f'token refresh failed (HTTP {exc.code}): {detail}; run `ringo login openai`',
                        fatal=True) from None
    except (OSError, ValueError) as exc:
        raise SiwcError(f'token refresh failed: {exc}', fatal=True) from None
    if not data.get('scope') and record.get('scope'):
        data = {**data, 'scope': record['scope']}
    prior_sub = record.get('sub') if isinstance(record.get('sub'), str) else None
    sub = prior_sub
    if data.get('id_token'):
        claims = validate_id_token(data['id_token'], client_id=client_id, jwks=fetch_jwks(opener),
                                   expected_sub=prior_sub)
        sub = claims['sub']
    return _persist_token_response(client_id, data, prior_refresh=refresh_token, sub=sub, state_dir=state_dir)


def load_valid_token(*, state_dir=None, now=None, opener=urllib.request.urlopen):
    """Load stored SIWC token, refreshing if within 60 seconds of expiry."""
    rec = _read_private_json(token_path(state_dir))
    if not isinstance(rec, dict) or not rec.get('access_token'):
        raise SiwcError('not signed in with ChatGPT; run `ringo login openai`', fatal=True)
    current = time.time() if now is None else now
    if current >= float(rec.get('expires_at', 0)) - 60:
        rec = refresh_tokens(rec, state_dir=state_dir, opener=opener)
    return rec


def is_signed_in(state_dir=None, *, require_sharing: bool = False) -> bool:
    try:
        rec = _read_private_json(token_path(state_dir))
    except SiwcError:
        return False
    if not isinstance(rec, dict) or not rec.get('access_token'):
        return False
    if require_sharing and not rec.get('sharing'):
        return False
    return True


def build_responses_payload(system: str, message: str, *, model: str | None = None) -> dict:
    """Build Responses API payload: `store: false`, `stream: true`, no `role: "system"` in `input`."""
    model = model or default_model()
    if not model:
        raise SiwcError(NO_MODEL, fatal=True)
    payload = {
        'model': model,
        'store': False,
        'stream': True,
        'input': [
            {
                'role': 'user',
                'content': [{'type': 'input_text', 'text': message}],
            }
        ],
    }
    if system:
        payload['instructions'] = system
    return payload


def parse_responses_sse(lines):
    """Parse Responses API SSE stream; require terminal `response.completed`, stop cleanly on cap error."""
    deltas = []
    completed = None
    total_bytes = 0
    for raw in lines:
        total_bytes += len(raw)
        if total_bytes > _MAX_SSE_BYTES:
            raise SiwcError('openai-plan SSE stream exceeded size limit')
        line = raw.decode('utf-8', 'replace') if isinstance(raw, bytes) else str(raw)
        line = line.strip()
        if not line or not line.startswith('data:'):
            continue
        payload_str = line[5:].strip()
        if payload_str == '[DONE]':
            continue
        try:
            event = json.loads(payload_str)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        kind = event.get('type')
        if kind == 'response.output_text.delta' and isinstance(event.get('delta'), str):
            deltas.append(event['delta'])
        elif kind == 'response.failed':
            resp = event.get('response') if isinstance(event.get('response'), dict) else {}
            err = resp.get('error') if isinstance(resp.get('error'), dict) else event.get('error') or {}
            code = str(err.get('code') or '')
            msg = str(err.get('message') or 'response failed')
            if code == LIMIT_EXCEEDED_CODE or LIMIT_EXCEEDED_CODE in msg:
                raise SharingLimitExceeded(
                    f'ChatGPT subscription sharing usage limit exceeded ({LIMIT_EXCEEDED_CODE}): {msg}'
                )
            raise SiwcError(f'openai-plan response.failed ({code or "error"}): {msg}')
        elif kind == 'response.completed':
            completed = event.get('response') if isinstance(event.get('response'), dict) else {}

    if completed is None:
        raise SiwcError('openai-plan stream ended without terminal response.completed event')

    text = ''.join(deltas).strip()
    if not text:
        parts = []
        for item in completed.get('output') or []:
            if not isinstance(item, dict):
                continue
            for block in item.get('content') or []:
                if isinstance(block, dict) and isinstance(block.get('text'), str):
                    parts.append(block['text'])
        text = ''.join(parts).strip()
    if not text:
        raise SiwcError('openai-plan response.completed contained no output text')

    u = completed.get('usage') if isinstance(completed.get('usage'), dict) else {}
    usage = None
    if isinstance(u.get('input_tokens'), int) and isinstance(u.get('output_tokens'), int):
        details = u.get('input_tokens_details') if isinstance(u.get('input_tokens_details'), dict) else {}
        cached = details.get('cached_tokens', 0)
        cached = cached if isinstance(cached, int) and cached >= 0 else 0
        written = details.get('cache_write_tokens')
        if written is None:
            # Older subscription payloads omit writes. Keep the historical zero rather than inventing a count.
            cache_write = 0
        elif type(written) is int and written >= 0:  # bool is an int subclass; reject JSON true/false
            cache_write = written
        else:
            return text, None
        if cached + cache_write > u['input_tokens']:
            return text, None
        usage = {
            'input': u['input_tokens'] - cached - cache_write,
            'cache_read': cached,
            'cache_write': cache_write,
            'output': u['output_tokens'],
            'cost_usd': None,
        }
    return text, usage


def call_responses(system: str, message: str, *, model: str | None = None, timeout_s: float = 300,
                   state_dir=None, opener=urllib.request.urlopen):
    """Execute one Responses API review call using the stored SIWC token (no fallback on 429 limit)."""
    rec = load_valid_token(state_dir=state_dir, opener=opener)
    if not rec.get('sharing'):
        raise SiwcError(
            f'ChatGPT subscription sharing permission ({SHARING_SCOPE}) was not granted; '
            're-run `ringo login openai` and approve sharing',
            fatal=True,
        )
    payload = build_responses_payload(system, message, model=model or default_model())
    req = urllib.request.Request(
        RESPONSES_URL,
        data=json.dumps(payload).encode('utf-8'),
        method='POST',
        headers={
            'Authorization': f"Bearer {rec['access_token']}",
            'Content-Type': 'application/json',
            'Accept': 'text/event-stream',
        },
    )
    try:
        with opener(req, timeout=timeout_s) as resp:
            return parse_responses_sse(resp)
    except urllib.error.HTTPError as exc:
        with exc:
            body = exc.read(_MAX_HTTP_ERR_BYTES).decode('utf-8', 'replace')
        if exc.code == 429 and LIMIT_EXCEEDED_CODE in body:
            raise SharingLimitExceeded(
                f'HTTP 429 {LIMIT_EXCEEDED_CODE}: ChatGPT subscription sharing cap reached; stopping cleanly without fallback'
            ) from None
        raise SiwcError(f'openai-plan HTTP {exc.code}: {body[:300]}', fatal=(exc.code in (401, 403, 429))) from None
    except OSError as exc:
        raise SiwcError(f'openai-plan network error: {exc}') from None


def login_cli(argv=None, *, state_dir=None):
    """CLI handler for `ringo login openai [--status | --logout | --port N | --no-browser]`."""
    parser = argparse.ArgumentParser(prog='ringo login', description='Sign in to supported OAuth providers.')
    parser.add_argument('provider', choices=('openai',), help='provider to sign in to (openai)')
    parser.add_argument('--status', action='store_true', help='show current Sign in with ChatGPT status')
    parser.add_argument('--logout', action='store_true', help='remove stored Sign in with ChatGPT tokens')
    parser.add_argument('--port', type=int, default=0, help='loopback port on 127.0.0.1 (0 = ephemeral)')
    parser.add_argument('--no-browser', action='store_true', help='print the authorize URL without opening a browser')
    parser.add_argument('--new-client', action='store_true', help='force fresh dynamic client registration')
    args = parser.parse_args(argv)

    p = token_path(state_dir)
    if args.status:
        rec = _read_private_json(p)
        if not isinstance(rec, dict) or not rec.get('access_token'):
            print(json.dumps({'provider': 'openai', 'signed_in': False, 'sharing': False}))
            return 1
        cid = str(rec.get('client_id') or '')
        print(json.dumps({
            'provider': 'openai',
            'signed_in': True,
            'sharing': bool(rec.get('sharing')),
            'client_id_prefix': cid[:12] + ('...' if len(cid) > 12 else ''),
            'expires_at': rec.get('expires_at'),
        }))
        return 0

    if args.logout:
        if p.exists():
            p.unlink()
            print('Removed stored Sign in with ChatGPT tokens.')
        else:
            print('No Sign in with ChatGPT tokens were stored.')
        return 0

    existing_rec = _read_private_json(p)
    saved_client_id = None
    if not args.new_client and isinstance(existing_rec, dict):
        saved_client_id = existing_rec.get('client_id') or existing_rec.get('pending_client_id')
        if not isinstance(saved_client_id, str) or not saved_client_id:
            saved_client_id = None

    host_id = ensure_host_id(state_dir)
    verifier, challenge = pkce_pair()
    state = secrets.token_urlsafe(24)
    nonce = secrets.token_urlsafe(24)
    captured = {}

    expected_hosts = set()

    class CallbackHandler(BaseHTTPRequestHandler):
        def setup(self):
            self.request.settimeout(5.0)
            super().setup()

        def do_GET(self):
            host = (self.headers.get('Host') or '').strip().lower()
            if host not in expected_hosts:
                self.send_response(403)
                self.end_headers()
                return
            parsed = urllib.parse.urlsplit(self.path)
            if parsed.path != '/auth/callback':
                self.send_response(404)
                self.end_headers()
                return
            params = urllib.parse.parse_qs(parsed.query, keep_blank_values=False)
            got_states = params.get('state') or []
            if len(got_states) != 1 or not secrets.compare_digest(got_states[0], state):
                self.send_response(400)
                self.send_header('Content-Type', 'text/plain; charset=utf-8')
                self.end_headers()
                self.wfile.write(b'Invalid OAuth state; ignoring request.\n')
                return
            captured['query'] = parsed.query
            self.send_response(200)
            self.send_header('Content-Type', 'text/plain; charset=utf-8')
            self.end_headers()
            self.wfile.write(b'Sign in with ChatGPT received. You may close this tab and return to Ringo.\n')

        def log_message(self, format, *a):
            pass

    server = HTTPServer(('127.0.0.1', args.port), CallbackHandler)
    port = server.server_address[1]
    expected_hosts.add(f'127.0.0.1:{port}')
    server.timeout = 5
    redirect_uri = loopback_redirect_uri(port)
    url = build_authorize_url(
        port=port,
        host_id=host_id,
        code_challenge=challenge,
        state=state,
        nonce=nonce,
        client_id=saved_client_id,
    )
    print(f'Open this URL to sign in with ChatGPT:\n  {url}', file=sys.stderr)
    if not args.no_browser:
        webbrowser.open(url)
    deadline = time.monotonic() + 120.0
    try:
        while 'query' not in captured:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise SiwcError('timed out waiting for Sign in with ChatGPT callback', fatal=True)
            server.timeout = min(5.0, remaining)
            server.handle_request()
    finally:
        server.server_close()

    code, client_id = parse_callback_query(captured['query'], state, fallback_client_id=saved_client_id)
    # Reauthorizing a saved registration must come back as the same ChatGPT account; another account needs
    # `--new-client` (or `--logout` first), so one account's registration is never silently reused for another.
    saved_sub = existing_rec.get('sub') if saved_client_id and isinstance(existing_rec, dict) else None
    rec = exchange_code(
        code=code,
        client_id=client_id,
        code_verifier=verifier,
        redirect_uri=redirect_uri,
        expected_nonce=nonce,
        expected_sub=saved_sub if isinstance(saved_sub, str) and saved_sub else None,
        state_dir=state_dir,
    )
    print(json.dumps({'provider': 'openai', 'signed_in': True, 'sharing': rec['sharing']}))
    return 0
