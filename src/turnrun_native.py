"""Native subscription process boundary for future standalone RRSI execution.

No API-key route, owner home, task source, grader or general network is exposed to the
provider container. Offline probing is permitted in a child; inference always refuses it.
This is a process adapter, not certification of Session scenarios or a live campaign.
"""
import argparse
import base64
import ipaddress
import json
import os
from pathlib import Path
import queue
import re
import socket
import stat
import subprocess
import threading
import time

from turnrun import ledger_append, outside_repo, sha256_file, usage_of
from turnrun_isolation import DockerSandbox

AUTHORITY = 'api.anthropic.com:443'
FRAME_BYTES = 512 * 1024
PROMPT_BYTES = 128 * 1024
# Each downstream frame re-serializes the prompt with JSON escaping, so admit a
# prompt only when its escaped form leaves room for the rest of the frame.
PROMPT_FRAME_BYTES = FRAME_BYTES - 64 * 1024


def prompt_fits(prompt):
    return (isinstance(prompt, str) and len(prompt.encode()) <= PROMPT_BYTES
            and len(json.dumps(prompt).encode()) <= PROMPT_FRAME_BYTES)
CHUNK_BYTES = 16384
USAGE_FIELDS = {'input': 'input_tokens', 'cache_write': 'cache_creation_input_tokens',
                'cache_read': 'cache_read_input_tokens', 'output': 'output_tokens'}


def retained_usage(events):
    """Preserve complete usage, or observed aggregate/message lower bounds without overlap."""
    finals = [e for e in events if e.get('type') == 'result']
    observed = {key: 0 for key in USAGE_FIELDS}
    for final in finals:
        aggregate = final.get('usage')
        if isinstance(aggregate, dict):
            for key, field in USAGE_FIELDS.items():
                n = aggregate.get(field)
                if type(n) is int and n >= 0:
                    observed[key] = max(observed[key], n)
    if len(finals) == 1:
        aggregate = finals[0].get('usage')
        aggregate = aggregate if isinstance(aggregate, dict) else {}
        counts = {key: aggregate.get(field) for key, field in USAGE_FIELDS.items()}
        if all(type(n) is int and n >= 0 for n in counts.values()):
            return {**counts, 'counted': True, 'uncounted_calls': 0}
    messages = {}
    for event in events:
        message = event.get('message') if event.get('type') == 'assistant' else None
        if not isinstance(message, dict) or not isinstance(message.get('id'), str):
            continue
        row = messages.setdefault(message['id'], {key: 0 for key in USAGE_FIELDS})
        reported = message.get('usage')
        reported = reported if isinstance(reported, dict) else {}
        for key, field in USAGE_FIELDS.items():
            n = reported.get(field)
            if type(n) is int and n >= 0:
                row[key] = max(row[key], n)
    return {**{key: max(observed[key], sum(row[key] for row in messages.values())) for key in USAGE_FIELDS},
            'counted': False, 'uncounted_calls': 1}


class NativeProfileError(ValueError):
    """A fixed controller diagnostic, safe to retain without provider response text."""


def native_diagnostics(events, reason, exit_code=None):
    """Keep failure categories and status only; never persist raw provider messages."""
    finals = [event for event in events if event.get('type') == 'result']
    final = finals[-1] if finals else {}
    messages = [event for event in events if event.get('isApiErrorMessage') is True or
                event.get('error') in ('model_not_found', 'authentication_failed', 'rate_limit')]
    text = ' '.join(str(event.get('error', '')) + ' ' +
                    json.dumps(event.get('message', {})) for event in messages)
    if final.get('is_error') is True:
        text += ' ' + str(final.get('result', '')) + ' ' + json.dumps(final.get('errors', []))
    text = text.lower()
    status = final.get('api_error_status')
    if type(status) is not int or not 100 <= status <= 599:
        status = None
    structured_map = {
        'model_not_found': 'model_unavailable',
        'authentication_error': 'authentication_failed',
        'authentication_failed': 'authentication_failed',
        'invalid_api_key': 'authentication_failed',
        'permission_error': 'permission_denied',
        'rate_limit_error': 'rate_limited',
        'rate_limit': 'rate_limited',
        'invalid_request_error': 'invalid_request',
    }
    status_map = {
        401: 'authentication_failed',
        403: 'permission_denied',
        429: 'rate_limited',
        404: 'resource_unavailable',
        400: 'invalid_request',
    }
    category = None
    for ev in (*messages, final):
        if not isinstance(ev, dict):
            continue
        err = ev.get('error')
        codes = []
        if isinstance(err, str):
            codes.append(err.lower())
        elif isinstance(err, dict):
            for k in ('type', 'code'):
                if isinstance(err.get(k), str):
                    codes.append(err[k].lower())
        msg = ev.get('message')
        if isinstance(msg, dict) and isinstance(msg.get('error'), dict):
            for k in ('type', 'code'):
                if isinstance(msg['error'].get(k), str):
                    codes.append(msg['error'][k].lower())
        for code in codes:
            if code in structured_map:
                category = structured_map[code]
                break
        if category is not None:
            break
    if category is None:
        if 'claude code' in text and 'does not support this model' in text:
            category = 'native_cli_incompatible'
        elif 'model_not_found' in text or 'issue with the selected model' in text:
            category = 'model_unavailable'
        elif any(marker in text for marker in ('authentication_error', 'authentication_failed',
                                               'invalid_api_key', 'invalid bearer', 'not logged in')) or status == 401:
            category = 'authentication_failed'
        elif 'permission_error' in text or 'forbidden' in text or status == 403:
            category = 'permission_denied'
        elif 'rate_limit_error' in text or 'rate_limit' in text or status == 429:
            category = 'rate_limited'
        elif status == 404:
            category = 'resource_unavailable'
        elif 'connection error' in text or 'unable to connect' in text:
            category = 'connection_failed'
        elif status == 400:
            category = 'invalid_request'
        elif messages or final.get('is_error') is True:
            category = 'unclassified_provider_error'
    subtype = final.get('subtype')
    if subtype not in ('success', 'error_during_execution', 'error_max_turns',
                       'error_max_budget_usd', 'error_max_structured_output_retries'):
        subtype = 'unknown' if finals else None
    return {'reason': reason, 'native_exit_code': exit_code,
            'initialization_seen': any(event.get('type') == 'system' and
                                       event.get('subtype') == 'init' for event in events),
            'final_result_count': len(finals), 'final_subtype': subtype,
            'api_error_status': status, 'provider_error_category': category}


class NativeAttemptError(ValueError):
    def __init__(self, reason, events, exit_code=None):
        super().__init__(reason)
        self.result = {'outcome': 'failed', 'usage': retained_usage(events),
                       'diagnostics': native_diagnostics(events, reason, exit_code)}


def save_native_error(events, path, credential):
    """Keep a bounded error excerpt privately; never add provider text to public diagnostics."""
    finals = [event for event in events if event.get('type') == 'result']
    if len(finals) != 1 or finals[0].get('is_error') is not True:
        return False
    final = finals[0]
    text = json.dumps({'result': final.get('result'), 'errors': final.get('errors')},
                      ensure_ascii=False)
    if credential:
        text = text.replace(credential, '[REDACTED]')
    text = re.sub(r'sk-ant-[A-Za-z0-9_-]+', '[REDACTED]', text)
    text = re.sub(r'(?i)\bbearer\s+[^\s"\\]+', 'Bearer [REDACTED]', text)
    target = outside_repo(path, 'private native error evidence')
    row = {'api_error_status': native_diagnostics(events, 'provider error')['api_error_status'],
           'error_excerpt': text[:8192], 'truncated': len(text) > 8192}
    # Refuse preexisting files (including symlinks); never widen credential-file permissions.
    descriptor = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, 'w', encoding='utf-8') as out:
        json.dump(row, out, indent=2)
        out.write('\n')
    return True


def oauth_token(path):
    if Path(path).is_symlink():
        raise ValueError('token must be a private ordinary file, not a symlink')
    path = outside_repo(path, 'dedicated subscription token')
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size > 4096 or info.st_mode & 0o077:
        raise ValueError('token must be a private ordinary file (mode 0600)')
    token = path.read_text().strip()
    if not token.startswith('sk-ant-oat') or any(c.isspace() for c in token):
        raise ValueError('a dedicated native subscription OAuth token is required; API keys are refused')
    return token


def credential_payer(credential, *, offline=False):
    """Classify who pays for a run based on the credential shape (never logs the credential)."""
    if offline:
        return 'local'
    if not isinstance(credential, str) or not credential:
        return 'unknown'
    if credential.startswith('sk-ant-api'):
        return 'api_key'
    if credential.startswith('sk-ant-oat'):
        return 'oauth'
    return 'unknown'


# Passed in place of a token file (`certify --api-key-from-env`): the owner chose to bill this run to the API key in
# ANTHROPIC_API_KEY. A key in the environment is never picked up without it, so a run that forgot its token file
# fails instead of quietly moving from the subscription to API billing.
API_KEY_FROM_ENV = 'env:ANTHROPIC_API_KEY'


def eval_credential(path, *, env=None):
    """Load an eval credential: an sk-ant-oat OAuth token or sk-ant-api key from a 0600 file, or the API key in
    ANTHROPIC_API_KEY when `path` is API_KEY_FROM_ENV."""
    if path == API_KEY_FROM_ENV:
        api_key = (os.environ if env is None else env).get('ANTHROPIC_API_KEY', '').strip()
        if api_key.startswith('sk-ant-api') and not any(c.isspace() for c in api_key):
            return api_key
        raise ValueError('--api-key-from-env needs an Anthropic API key (sk-ant-api...) in ANTHROPIC_API_KEY')
    if path is None:
        raise ValueError('pass --token-file (subscription token or API key file), or --api-key-from-env to bill '
                         'ANTHROPIC_API_KEY')
    if Path(path).is_symlink():
        raise ValueError('credential must be a private ordinary file, not a symlink')
    resolved = outside_repo(path, 'eval credential')
    flags = os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0)
    try:
        fd = os.open(resolved, flags)
    except OSError as exc:
        raise ValueError(f'credential must be a private ordinary file: {exc}') from None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > 4096 or (info.st_mode & 0o077):
            raise ValueError('credential must be a private ordinary file (mode 0600)')
        if hasattr(os, 'getuid') and info.st_uid != os.getuid():
            raise ValueError('credential must be owned by the current user')
        with os.fdopen(fd, 'r', encoding='utf-8') as f:
            fd = -1
            token = f.read(4097).strip()
    finally:
        if fd >= 0:
            os.close(fd)
    if (token.startswith('sk-ant-api') or token.startswith('sk-ant-oat')) and not any(c.isspace() for c in token):
        return token
    raise ValueError('credential must be an Anthropic API key (sk-ant-api...) or OAuth token (sk-ant-oat...)')


def provider_socket(authority):
    if authority != AUTHORITY:
        raise ValueError('only the pinned provider authority is permitted')
    # Resolve in the trusted controller and reject private/link-local/loopback destinations.
    addresses = socket.getaddrinfo('api.anthropic.com', 443, type=socket.SOCK_STREAM)
    if not addresses or any(not ipaddress.ip_address(item[4][0]).is_global for item in addresses):
        raise ValueError('provider DNS returned a non-public destination')
    family, kind, protocol, _, address = addresses[0]
    sock = socket.socket(family, kind, protocol)
    try:
        sock.settimeout(10)
        sock.connect(address)
        sock.settimeout(1)
        return sock
    except BaseException:
        sock.close()
        raise


def native_result(events, code, model, worker_required=True):
    """Use aggregate final usage exactly once; missing/error output never becomes zero."""
    initial = [e for e in events if e.get('type') == 'system' and e.get('subtype') == 'init']
    finals = [e for e in events if e.get('type') == 'result']
    expected = ['mcp__trial__worker'] if worker_required else []
    if len(initial) != 1 or initial[0].get('tools') != expected:
        raise NativeProfileError('native tool discovery differs from the fixed profile')
    servers = initial[0].get('mcp_servers', [])
    if worker_required and (not isinstance(servers, list) or len(servers) != 1
            or not isinstance(servers[0], dict) or servers[0].get('name') != 'trial'
            or servers[0].get('status') != 'connected'):
        raise NativeProfileError('the fixed worker MCP server did not connect')
    if not worker_required and servers != []:
        raise NativeProfileError('native startup exposed an unexpected MCP server')
    if initial[0].get('model') != model or len(finals) != 1:
        raise NativeProfileError('provider model or final result differs from the pinned request')
    final = finals[0]
    model_usage = final.get('modelUsage')
    if final.get('is_error') is True and model_usage == {}:
        raise NativeProfileError('native provider failed before reporting model usage')
    if not isinstance(model_usage, dict) or set(model_usage) != {model}:
        raise NativeProfileError('native usage includes an unpinned or unknown model')
    counts = final.get('usage')
    if not isinstance(counts, dict):
        raise NativeProfileError('native aggregate usage is incomplete')
    usage = {key: counts.get(field) for key, field in USAGE_FIELDS.items()}
    if any(type(n) is not int or n < 0 for n in usage.values()):
        raise NativeProfileError('native aggregate usage is incomplete')
    result = {'outcome': 'done' if code == 0 and final.get('is_error') is False
            and final.get('subtype') == 'success' else 'failed',
            'usage': {**usage, 'counted': True, 'uncounted_calls': 0},
            'reply': final.get('result', ''), 'model': model,
            'model_turns': final.get('num_turns'), 'provider_requests': None}
    if result['outcome'] != 'done':
        result.pop('reply')
        result['diagnostics'] = native_diagnostics(events, 'native process returned failure', code)
    return result


class NativeBroker(DockerSandbox):
    """One disposable, network-disabled provider process, separate from worker and checker."""
    BRIDGE = 'turnrun_native_bridge.py'
    REPLAY_MODEL = 'claude-sonnet-4-6'
    credential = staticmethod(eval_credential)
    parse_result = staticmethod(native_result)
    attempt_error = staticmethod(NativeAttemptError)
    connect_provider = staticmethod(provider_socket)
    save_error = staticmethod(save_native_error)

    def validate_model(self, model):
        if not isinstance(model, str) or not model.startswith('claude-') or len(model) > 128:
            raise ValueError('pin a full Claude model name')

    def validate_event(self, event, model):
        if event.get('type') == 'system' and event.get('subtype') == 'init':
            if event.get('tools') != ['mcp__trial__worker'] or event.get('model') != model:
                raise NativeProfileError('native startup exposed unexpected tools or model')

    def probe(self):
        row = json.loads(self._call(['exec', self.id, 'python3', '-I',
                         '/opt/ringo/'+self.BRIDGE, '--probe'], timeout=30, limit=8192))
        required = ('direct_network_denied', 'owner_home_absent', 'docker_socket_absent',
                    'managed_settings_absent', 'task_workspace_empty')
        if row.get('uid') != 65532 or any(row.get(key) is not True for key in required):
            raise ValueError('native process containment probe failed')
        if row.get('bridge_sha256') != sha256_file(Path(__file__).parent / self.BRIDGE):
            raise ValueError('native image bridge differs from the selected controller source')
        return {**row, 'image': self.image, 'provider_calls': 0, 'live_certified': False}

    def exercise_transport(self, endpoint, *, native=False, session_request=None, on_event=None, error_file=None):
        """Exercise real broker-container -> controller -> worker transport with no model."""
        self.probe()
        if session_request is not None:
            native = True
        mode = '--exercise-session' if session_request is not None else '--exercise-native' if native else '--exercise'
        with subprocess.Popen([self.docker, 'exec', '-i', self.id, 'python3', '-I',
                               '/opt/ringo/turnrun_native_bridge.py', mode],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            if session_request is not None:
                proc.stdin.write(json.dumps(session_request).encode()+b'\n')
                proc.stdin.flush()
            messages = queue.Queue(maxsize=8)
            def read():
                try:
                    while line := proc.stdout.readline(FRAME_BYTES+1):
                        if len(line) > FRAME_BYTES or not line.endswith(b'\n'):
                            raise ValueError('oversized transport probe frame')
                        messages.put(json.loads(line), timeout=5)
                except Exception:
                    messages.put({'type': 'fault'}, timeout=5)
                finally:
                    messages.put({'type': 'eof'}, timeout=5)
            threading.Thread(target=read, daemon=True).start()
            deadline = time.monotonic()+45
            events, code = [], None
            try:
                while True:
                    frame = messages.get(timeout=max(0.01, deadline-time.monotonic()))
                    if frame.get('type') == 'mcp':
                        reply = {'type': 'mcp', 'id': frame['id'],
                                 'message': endpoint.dispatch(frame['message'])}
                        proc.stdin.write(json.dumps(reply).encode()+b'\n')
                        proc.stdin.flush()
                    elif native and frame.get('type') == 'event':
                        events.append(frame['event'])
                        if on_event is not None:
                            on_event(frame['event'])
                    elif native and frame.get('type') == 'exit':
                        code = frame['code']
                    elif native and frame.get('type') == 'offline-native':
                        result = native_result(events, code, 'claude-sonnet-4-6')
                        if result['outcome'] != 'done' or (session_request is None and (
                                not frame['tool_result_seen'] or frame['replay_requests'] != 2)):
                            raise ValueError('actual native CLI protocol replay failed')
                        proc.wait(timeout=5)
                        return {**frame, 'result': result}
                    elif frame.get('type') == 'exercise':
                        proc.wait(timeout=5)
                        if proc.returncode or frame['result'].get('error'):
                            raise ValueError(f'native transport probe failed (exit {proc.returncode})')
                        return frame
                    else:
                        raise ValueError(f'native transport probe failed ({frame.get("type")})')
            except Exception as exc:
                if native:
                    if error_file is not None:
                        save_native_error(events, error_file, 'sk-ant-oat01-offline-placeholder')
                    failure = NativeAttemptError('offline replay: '+str(exc), events, code)
                    raise failure from None
                raise
            finally:
                if proc.poll() is None:
                    self._call(['stop', '--time', '1', self.id], timeout=15, limit=8192)
                    self.stopped = True
                    proc.kill()
                    proc.wait(timeout=10)

    def run(self, *, prompt, instruction, model, token_file, endpoint, token_cap,
            seconds=300, max_turns=8, error_file=None, persistent=False, resume=None, on_event=None):
        return self._run(prompt=prompt, instruction=instruction, model=model, token_file=token_file,
                         endpoint=endpoint, token_cap=token_cap, seconds=seconds, max_turns=max_turns,
                         error_file=error_file, persistent=persistent, resume=resume, on_event=on_event)

    def replay(self, *, prompt, endpoint, token_cap, seconds=120, resume=None, on_event=None, error_file=None):
        """Exercise the same controller and native continuation against local synthetic HTTP.

        No credential is read and upstream sockets are unconditionally refused. This
        cannot select a live model/provider or turn a replay into inference.
        """
        result = self._run(prompt=prompt, instruction='Use only the provided worker.',
                          model=self.REPLAY_MODEL, token_file=None, endpoint=endpoint,
                          token_cap=token_cap, seconds=seconds, max_turns=4, persistent=True,
                          resume=resume, on_event=on_event, error_file=error_file, offline=True)
        return {**result, 'synthetic': True, 'provider_calls': 0}

    def _run(self, *, prompt, instruction, model, token_file, endpoint, token_cap,
             seconds, max_turns, error_file=None, persistent=False, resume=None, on_event=None, offline=False):
        if 'RINGO_CHILD' in os.environ and not offline:
            raise ValueError('live native execution refuses RINGO_CHILD; use a standalone session')
        self.validate_model(model)
        if not prompt_fits(prompt):
            raise ValueError('prompt exceeds its limit')
        if not isinstance(instruction, str) or len(instruction.encode()) > 4096:
            raise ValueError('instruction exceeds its limit')
        if type(seconds) is not int or not 1 <= seconds <= self.lifetime - 15:
            raise ValueError('native wall limit must fit the broker lease')
        if type(max_turns) is not int or not 1 <= max_turns <= 32:
            raise ValueError('native turn limit must be from 1 through 32')
        if type(token_cap) is not int or not 1 <= token_cap <= 10000000:
            raise ValueError('a numeric per-attempt token reservation is required')
        if endpoint.worker.id == self.id or endpoint.failed or not endpoint.server:
            raise ValueError('native broker requires a separate active worker endpoint')
        if type(persistent) is not bool or resume is not None and (not persistent or not isinstance(resume, str)
                or not re.fullmatch(r'[a-zA-Z0-9_-]{1,128}', resume)):
            raise ValueError('invalid native continuation request')
        self.probe()
        credential = 'sk-ant-oat01-offline-placeholder' if offline else self.credential(token_file)
        request = {'prompt': prompt, 'instruction': instruction, 'model': model,
                   'oauth_token': credential, 'max_turns': max_turns}
        if persistent:
            request.update(persistent=True, resume=resume)
        command = [self.docker, 'exec', '-i', self.id, 'python3', '-I', '/opt/ringo/'+self.BRIDGE]
        if offline:
            command.append('--exercise-session')
        frames = queue.Queue(maxsize=16)
        events, tunnels = [], {}
        private_error_saved = False
        def retain_error(result):
            nonlocal private_error_saved
            if error_file is not None:
                if not private_error_saved:
                    try:
                        private_error_saved = self.save_error(events, error_file, credential)
                    except (OSError, ValueError):
                        pass
                result['diagnostics']['private_error_saved'] = private_error_saved
            return result
        writer_lock = threading.Lock()
        stop = threading.Event()
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL) as proc:
            def send(frame):
                data = json.dumps(frame, allow_nan=False).encode() + b'\n'
                if len(data) > FRAME_BYTES:
                    raise ValueError('controller frame too large')
                with writer_lock:
                    proc.stdin.write(data)
                    proc.stdin.flush()

            def read():
                try:
                    while line := proc.stdout.readline(FRAME_BYTES + 1):
                        if len(line) > FRAME_BYTES or not line.endswith(b'\n'):
                            raise ValueError('oversized native frame')
                        frames.put(json.loads(line), timeout=5)
                except Exception:
                    frames.put({'type': 'fault'}, timeout=5)
                finally:
                    frames.put({'type': 'eof'}, timeout=5)

            def upstream(key, conn):
                try:
                    while not stop.is_set():
                        try:
                            data = conn.recv(CHUNK_BYTES)
                        except socket.timeout:
                            continue
                        if not data:
                            break
                        send({'type': 'data', 'id': key, 'data': base64.b64encode(data).decode()})
                except (OSError, ValueError):
                    pass
                finally:
                    if not stop.is_set():
                        try:
                            send({'type': 'close', 'id': key})
                        except OSError:
                            pass

            total, network_bytes, opened, exit_code = 0, 0, set(), None
            succeeded = False
            deadline = time.monotonic() + seconds
            def expire():
                stop.set()
                try:
                    self._call(['stop', '--time', '1', self.id], timeout=15, limit=8192)
                except Exception:
                    pass  # The independent container lease is the final cleanup fallback.
            timer = threading.Timer(seconds, expire)
            timer.daemon = True
            try:
                timer.start()
                send(request)
                # The OAuth credential exists only in this pipe and the provider environment;
                # it never enters Docker argv, inspection metadata, task env or a trace.
                request.clear()
                threading.Thread(target=read, daemon=True).start()
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError('native wall limit reached; usage is unknown')
                    try:
                        frame = frames.get(timeout=remaining)
                    except queue.Empty:
                        raise TimeoutError('native wall limit reached; usage is unknown') from None
                    kind, key = frame.get('type'), frame.get('id')
                    if kind == 'event':
                        event = frame['event']
                        total += len(json.dumps(event).encode())
                        if total > 8 * 1024 * 1024 or not isinstance(event, dict):
                            raise ValueError('native event limit exceeded')
                        events.append(event)
                        self.validate_event(event, model)
                        if on_event is not None:
                            on_event(event)
                    elif kind == 'mcp':
                        send({'type': 'mcp', 'id': key, 'message': endpoint.dispatch(frame['message'])})
                    elif kind == 'open':
                        if offline:
                            raise ValueError('upstream traffic is forbidden in offline replay')
                        if type(key) is not int or key in opened or len(opened) >= 256 or len(tunnels) >= 8:
                            raise ValueError('native tunnel admission limit reached')
                        conn = self.connect_provider(frame.get('authority'))
                        opened.add(key)
                        tunnels[key] = conn
                        send({'type': 'opened', 'id': key})
                        threading.Thread(target=upstream, args=(key, conn), daemon=True).start()
                    elif kind == 'data':
                        data = base64.b64decode(frame['data'], validate=True)
                        network_bytes += len(data)
                        if type(key) is not int or key not in opened or len(data) > CHUNK_BYTES or network_bytes > 32*1024*1024:
                            raise ValueError('invalid native tunnel chunk')
                        if key in tunnels:
                            tunnels[key].sendall(data)
                    elif kind == 'close':
                        conn = tunnels.pop(key, None)
                        if conn:
                            conn.close()
                    elif kind == 'exit':
                        exit_code = frame['code']
                        break
                    else:
                        raise ValueError('native bridge failed; preserve the full token reservation')
                bridge_code = proc.wait(timeout=max(0.1, deadline-time.monotonic()))
                if bridge_code != 0:
                    raise NativeProfileError("native bridge exited unsuccessfully after its result frame")
                result = self.parse_result(events, exit_code, model)
                if result['outcome'] != 'done':
                    retain_error(result)
                if sum(result['usage'][k] for k in ('input', 'cache_write', 'cache_read', 'output')) > token_cap:
                    result['outcome'] = 'budget'
                result['payer'] = credential_payer(credential, offline=offline)
                succeeded = result['outcome'] == 'done'
                return result
            except Exception as exc:
                reason = str(exc) if isinstance(exc, NativeProfileError) else type(exc).__name__+' during native attempt'
                failure = self.attempt_error(reason, events, exit_code)
                retain_error(failure.result)
                raise failure from None
            finally:
                timer.cancel()
                stop.set()
                for conn in tunnels.values():
                    conn.close()
                # A successful scenario turn may keep its private native session for the next
                # turn. Failure always stops it; the enclosing broker owns the scenario lease.
                cleanup_error = False
                try:
                    if not persistent or not succeeded:
                        self._call(['stop', '--time', '1', self.id], timeout=15, limit=8192)
                        self.stopped = True
                except Exception:
                    cleanup_error = True
                finally:
                    if proc.poll() is None:
                        proc.kill()
                    proc.wait(timeout=10)
                if cleanup_error:
                    failure = self.attempt_error('native container cleanup failed', events, exit_code)
                    # A prior failure may already have saved this attempt's private error.
                    retain_error(failure.result)
                    raise failure


def certify(*, image, worker_image, model, token_file, budget_tokens, seconds, work, profile='claude'):
    """One reserved standalone proof trial; not a campaign or Session certification."""
    if 'RINGO_CHILD' in os.environ:
        raise ValueError('native certification must run outside a Ringo child session')
    if type(budget_tokens) is not int or not 1 <= budget_tokens <= 100000:
        raise ValueError('explicit certification admission budget must be from 1 through 100000 tokens')
    if type(seconds) is not int or not 30 <= seconds <= 300:
        raise ValueError('certification wall limit must be from 30 through 300 seconds')
    work = outside_repo(work, 'native certification evidence')
    # Fail before starting/reserving if authentication has not been provisioned.
    source_files = ('turnrun_native.py', 'turnrun_native_bridge.py', 'turnrun_broker.py', 'turnrun_isolation.py')
    broker_class = NativeBroker
    if profile == 'codex-luna-low':
        from turnrun_codex import CodexBroker, PROCESS_SOURCES, MODEL, subscription_auth
        if model != MODEL:
            raise ValueError('Codex process proof model differs from the pinned profile')
        broker_class, source_files = CodexBroker, PROCESS_SOURCES
        subscription_auth(token_file)
        payer = 'oauth'
    elif profile == 'claude':
        cred = eval_credential(token_file)
        payer = credential_payer(cred)
    else:
        raise ValueError('unknown process proof profile')
    work.mkdir(parents=True, exist_ok=False, mode=0o700)
    sources = {name: sha256_file(Path(__file__).parent / name) for name in source_files}
    plan = {'image': image, 'worker_image': worker_image, 'model': model,
            'budget_tokens': budget_tokens, 'seconds': seconds, 'max_turns': 4, 'sources': sources,
            'authorization_source': 'explicit standalone CLI --budget-tokens',
            'scope': 'one native authentication/tool-discovery/worker proof; no campaign or Session certification'}
    (work / 'plan.json').write_text(json.dumps(plan, indent=2)+'\n')
    ledger = work / 'ledger.jsonl'
    ledger_append(ledger, {'kind': 'start', 'cap': budget_tokens, 'plan_sha256': sha256_file(work / 'plan.json')})
    # A fresh nonce proves this trial's worker actually executed the fixed tool.
    import secrets
    from turnrun_broker import WorkerEndpoint
    nonce = secrets.token_hex(24)
    report = {'process_profile_certified': False, 'live_campaign_certified': False,
              'provider_requests': None, 'known_tokens': None, 'reserved_tokens': budget_tokens,
              'payer': payer,
              'image': image, 'worker_image': worker_image, 'model': model, 'sources': sources}
    if profile != 'claude':
        report['profile'] = profile

    def retain_result(result):
        counts, total = usage_of(result)
        lower_bound = sum((counts or {}).values())
        report.update(result=result, known_tokens=total,
                      reserved_tokens=0 if total is not None else max(budget_tokens, lower_bound))
        if 'diagnostics' in result:
            report['diagnostics'] = result['diagnostics']
        ledger_append(ledger, {'kind': 'finish', 'tokens': total, 'lower_bound': lower_bound, 'result': result})
        return total

    try:
        with DockerSandbox(worker_image, lifetime=seconds+60) as worker:
            with WorkerEndpoint(worker, lifetime=seconds+30) as endpoint:
                with broker_class(image, lifetime=seconds+45) as broker:
                    try:
                        result = broker.run(prompt='Use the worker tool to write exactly '+nonce+
                            ' followed by a newline to /work/native-proof.txt. Then finish.',
                            instruction='Use only the provided worker tool to complete the task.',
                            model=model, token_file=token_file, endpoint=endpoint,
                            token_cap=budget_tokens, seconds=seconds, max_turns=4,
                            error_file=work / 'provider-error.json')
                    except NativeAttemptError as exc:
                        # A teardown error must not replace a known provider result.
                        retain_result(exc.result)
                        raise
                    total = retain_result(result)
                    report['worker_calls'] = endpoint.calls
                    if result['outcome'] != 'done' or total is None or total > budget_tokens:
                        ledger_append(ledger, {'kind': 'halt', 'reason': 'usage or delivery gate failed'})
            submitted = worker.submission(work / 'submission')
            proof = submitted / 'native-proof.txt'
            valid = proof.is_file() and proof.read_bytes() == (nonce+'\n').encode()
            pins_valid = all(sha256_file(Path(__file__).parent / name) == value for name, value in sources.items())
            certified = bool(valid and pins_valid and endpoint.calls > 0
                and not endpoint.failed and result['outcome'] == 'done' and total is not None and total <= budget_tokens)
        # Certification includes successful teardown of every isolation boundary.
        report['process_profile_certified'] = certified
        ledger_append(ledger, {'kind': 'complete', 'process_profile_certified': certified,
                               'live_campaign_certified': False})
    except Exception as exc:
        report['process_profile_certified'] = False
        if isinstance(exc, NativeAttemptError) and 'result' not in report:
            retain_result(exc.result)
        report['error'] = type(exc).__name__
        ledger_append(ledger, {'kind': 'halt', 'reason': type(exc).__name__,
                               'reserved_tokens': report['reserved_tokens']})
    (work / 'report.json').write_text(json.dumps(report, indent=2)+'\n')
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    probe = sub.add_parser('probe', help='zero-inference native containment probe')
    probe.add_argument('--image', required=True)
    probe.add_argument('--report', required=True)
    live = sub.add_parser('certify', help='one explicitly budgeted native proof in a standalone session')
    for key in ('image', 'worker-image', 'model', 'work'):
        live.add_argument('--'+key, required=True)
    credential = live.add_mutually_exclusive_group(required=True)
    credential.add_argument('--token-file', help='0600 file holding the subscription token or an API key')
    credential.add_argument('--api-key-from-env', action='store_true',
                            help='bill this run to the API key in ANTHROPIC_API_KEY (recorded as payer api_key)')
    live.add_argument('--budget-tokens', type=int, required=True)
    live.add_argument('--seconds', type=int, default=120)
    args = parser.parse_args()
    if args.command == 'certify':
        kwargs = vars(args)
        kwargs.pop('command')
        if kwargs.pop('api_key_from_env'):
            kwargs['token_file'] = API_KEY_FROM_ENV
        result = certify(**kwargs)
        print(json.dumps({k: v for k, v in result.items() if k != 'result'}))
        return 0 if result['process_profile_certified'] else 2
    report = outside_repo(args.report, 'native probe report')
    with NativeBroker(args.image, lifetime=90) as broker:
        result = broker.probe()
    result['sources'] = {name: sha256_file(Path(__file__).parent / name) for name in
                         ('turnrun_native.py', 'turnrun_native_bridge.py', 'turnrun_isolation.py')}
    report.parent.mkdir(parents=True, exist_ok=True)
    with report.open('x') as out:
        json.dump(result, out, indent=2)
        out.write('\n')
    print(json.dumps(result))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
