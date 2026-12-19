"""Offline unit tests for Sign in with ChatGPT (SIWC) OAuth and openai-plan Responses API backend."""
import io
import json
import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest
import urllib.error
import urllib.parse

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / 'src'))

import check
import harness
import siwc


class _FakeResponse:
    def __init__(self, body_bytes):
        self._buf = io.BytesIO(body_bytes)

    def read(self, amt=-1):
        return self._buf.read(amt)

    def __iter__(self):
        return iter(self._buf)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


def _fake_id_token(claims: dict, header: dict | None = None) -> str:
    h = siwc._b64url(json.dumps(header or {'alg': 'RS256', 'typ': 'JWT'}).encode('utf-8'))
    p = siwc._b64url(json.dumps(claims).encode('utf-8'))
    return f'{h}.{p}.fakesig'


class SiwcOAuthTest(unittest.TestCase):
    def test_host_id_is_persistent_jwk_thumbprint_uri_with_0600_mode(self):
        with tempfile.TemporaryDirectory() as tmp:
            h1 = siwc.ensure_host_id(tmp)
            h2 = siwc.ensure_host_id(tmp)
            self.assertEqual(h1, h2)
            self.assertTrue(h1.startswith('urn:ietf:params:oauth:jwk-thumbprint:sha-256:'))
            if os.name != 'nt':
                mode = stat.S_IMODE(siwc.host_path(tmp).lstat().st_mode)
                self.assertEqual(mode, 0o600)

    def test_authorize_url_uses_strict_127_0_0_1_loopback_pkce_s256_and_dynamic_client(self):
        verifier, challenge = siwc.pkce_pair()
        self.assertGreater(len(verifier), 32)
        url = siwc.build_authorize_url(
            port=43210,
            host_id='urn:ietf:params:oauth:jwk-thumbprint:sha-256:abc',
            code_challenge=challenge,
            state='st-123',
            nonce='no-456',
        )
        parsed = urllib.parse.urlsplit(url)
        qs = urllib.parse.parse_qs(parsed.query)
        self.assertEqual(qs['client_id'], ['dynamic_agent_client'])
        self.assertEqual(qs['code_challenge_method'], ['S256'])
        self.assertEqual(qs['state'], ['st-123'])
        self.assertEqual(qs['nonce'], ['no-456'])
        self.assertEqual(qs['redirect_uri'], [siwc.loopback_redirect_uri(43210)])
        self.assertIn('127.0.0.1:43210/auth/callback', qs['redirect_uri'][0])
        self.assertNotIn('localhost', qs['redirect_uri'][0])
        self.assertIn('chatgpt.tokens.use.direct', qs['scope'][0].split())

    def test_callback_validates_state_and_requires_code_and_client_id(self):
        code, cid = siwc.parse_callback_query('code=abc&state=s1&client_id=oaiapp_123', 's1')
        self.assertEqual((code, cid), ('abc', 'oaiapp_123'))
        with self.assertRaises(siwc.SiwcError):
            siwc.parse_callback_query('code=abc&state=wrong&client_id=oaiapp_123', 's1')
        with self.assertRaises(siwc.SiwcError) as ctx:
            siwc.parse_callback_query('error=access_denied&state=wrong', 's1')
        self.assertIn('state mismatch', str(ctx.exception))
        with self.assertRaises(siwc.SiwcError):
            siwc.parse_callback_query('code=a&code=b&state=s1&client_id=oaiapp_123', 's1')
        with self.assertRaises(siwc.SiwcError):
            siwc.parse_callback_query('code=abc&state=s1', 's1')

    def test_exchange_preserves_existing_client_id_on_failure_and_validates_id_token(self):
        with tempfile.TemporaryDirectory() as tmp:
            # Pre-seed an existing working token record
            siwc._write_private_json(siwc.token_path(tmp), {
                'client_id': 'oaiapp_existing',
                'access_token': 'at_old',
                'refresh_token': 'rt_old',
                'expires_at': 9999999999,
                'scope': 'openid chatgpt.tokens.use.direct',
                'sharing': True,
                'sub': 'user_1',
            })
            seen_before_exchange = {}

            def fake_opener(req, timeout=30):
                saved = json.loads(siwc.token_path(tmp).read_text(encoding='utf-8'))
                seen_before_exchange['pending_client_id'] = saved.get('pending_client_id')
                seen_before_exchange['client_id'] = saved.get('client_id')
                id_tok = _fake_id_token({
                    'iss': siwc.ISSUER,
                    'aud': 'oaiapp_issued_1',
                    'exp': 9999999999,
                    'sub': 'user_1',
                    'nonce': 'nonce-abc',
                })
                return _FakeResponse(json.dumps({
                    'access_token': 'at_1',
                    'refresh_token': 'rt_1',
                    'id_token': id_tok,
                    'expires_in': 3600,
                    'scope': 'openid profile email offline_access resource.invoke chatgpt.tokens.use.direct',
                }).encode('utf-8'))

            rec = siwc.exchange_code(
                code='c1',
                client_id='oaiapp_issued_1',
                code_verifier='v1',
                redirect_uri=siwc.loopback_redirect_uri(43210),
                expected_nonce='nonce-abc',
                state_dir=tmp,
                opener=fake_opener,
            )
            self.assertEqual(seen_before_exchange['pending_client_id'], 'oaiapp_issued_1')
            self.assertEqual(seen_before_exchange['client_id'], 'oaiapp_existing')
            self.assertEqual(rec['client_id'], 'oaiapp_issued_1')
            self.assertEqual(rec['sub'], 'user_1')
            self.assertTrue(rec['sharing'])
            if os.name != 'nt':
                self.assertEqual(stat.S_IMODE(siwc.token_path(tmp).lstat().st_mode), 0o600)

            # Without chatgpt.tokens.use.direct, sharing must be False
            self.assertFalse(siwc.sharing_granted('openid profile email'))

    def test_id_token_validation_rejects_bad_nonce_issuer_aud_expiry_and_sub_switch(self):
        base = {'iss': siwc.ISSUER, 'aud': 'cid1', 'exp': 9999999999, 'sub': 'u1', 'nonce': 'n1'}
        siwc.validate_id_token(_fake_id_token(base), client_id='cid1', expected_nonce='n1', expected_sub='u1')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base), client_id='cid1', expected_nonce='wrong')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'iss': 'https://evil.example'}), client_id='cid1')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'aud': 'other'}), client_id='cid1')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'exp': 100}), client_id='cid1', now=1000)
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base), client_id='cid1', expected_sub='u2')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base, header={'alg': 'none'}), client_id='cid1')

    def test_refresh_omits_scope_passes_resource_and_rotates_refresh_token(self):
        with tempfile.TemporaryDirectory() as tmp:
            captured = {}

            def fake_opener(req, timeout=30):
                captured['body'] = urllib.parse.parse_qs(req.data.decode('utf-8'))
                return _FakeResponse(json.dumps({
                    'access_token': 'at_2',
                    'refresh_token': 'rt_2_rotated',
                    'expires_in': 3600,
                }).encode('utf-8'))

            old = {
                'client_id': 'oaiapp_issued_1',
                'access_token': 'at_1',
                'refresh_token': 'rt_1',
                'expires_at': 10,
                'scope': 'openid chatgpt.tokens.use.direct',
                'sharing': True,
                'sub': 'user_1',
            }
            new_rec = siwc.refresh_tokens(old, state_dir=tmp, opener=fake_opener)
            self.assertNotIn('scope', captured['body'])
            self.assertEqual(captured['body']['resource'], [siwc.RESOURCE])
            self.assertEqual(captured['body']['client_id'], ['oaiapp_issued_1'])
            self.assertEqual(new_rec['refresh_token'], 'rt_2_rotated')
            self.assertEqual(new_rec['sub'], 'user_1')
            self.assertTrue(new_rec['sharing'])


class SiwcResponsesApiTest(unittest.TestCase):
    def test_payload_sets_store_false_stream_true_and_no_system_role_in_input(self):
        payload = siwc.build_responses_payload('Review carefully.', 'diff here', model='gpt-5')
        self.assertIs(payload['store'], False)
        self.assertIs(payload['stream'], True)
        self.assertNotIn('previous_response_id', payload)
        self.assertEqual(payload['instructions'], 'Review carefully.')
        for item in payload['input']:
            self.assertNotEqual(item.get('role'), 'system')

    def test_sse_parses_deltas_and_terminal_completed_usage(self):
        events = [
            b'data: {"type":"response.output_text.delta","delta":"No defects "}\n',
            b'data: {"type":"response.output_text.delta","delta":"found."}\n',
            b'data: {"type":"response.completed","response":{"usage":{"input_tokens":120,"output_tokens":10,"input_tokens_details":{"cached_tokens":20}}}}\n',
        ]
        text, usage = siwc.parse_responses_sse(events)
        self.assertEqual(text, 'No defects found.')
        self.assertEqual(usage, {'input': 100, 'cache_read': 20, 'cache_write': 0, 'output': 10, 'cost_usd': None})

    def test_sse_stops_cleanly_on_sharing_limit_exceeded(self):
        events = [
            b'data: {"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"cap hit"}}}\n',
        ]
        with self.assertRaises(siwc.SharingLimitExceeded) as ctx:
            siwc.parse_responses_sse(events)
        self.assertTrue(ctx.exception.fatal)

    def test_denied_sharing_blocks_call_responses_without_network(self):
        with tempfile.TemporaryDirectory() as tmp:
            siwc._write_private_json(siwc.token_path(tmp), {
                'client_id': 'oaiapp_1',
                'access_token': 'at_live',
                'refresh_token': 'rt_1',
                'expires_at': 9999999999,
                'scope': 'openid profile email',
                'sharing': False,
            })
            called = []

            def should_not_call(req, timeout=30):
                called.append(req)
                raise AssertionError('network should not be called when sharing is False')

            with self.assertRaises(siwc.SiwcError) as ctx:
                siwc.call_responses('sys', 'msg', state_dir=tmp, opener=should_not_call)
            self.assertTrue(ctx.exception.fatal)
            self.assertFalse(called)
            self.assertFalse(siwc.is_signed_in(tmp, require_sharing=True))

    def test_http_429_sharing_limit_raises_fatal_without_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            siwc._write_private_json(siwc.token_path(tmp), {
                'client_id': 'oaiapp_1',
                'access_token': 'at_live',
                'refresh_token': 'rt_1',
                'expires_at': int(os.times().elapsed) + 9999999999,
                'scope': 'openid chatgpt.tokens.use.direct',
                'sharing': True,
            })

            def fake_429(req, timeout=30):
                raise urllib.error.HTTPError(
                    req.full_url,
                    429,
                    'Too Many Requests',
                    {},
                    io.BytesIO(b'{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}'),
                )

            with self.assertRaises(siwc.SharingLimitExceeded) as ctx:
                siwc.call_responses('sys', 'msg', state_dir=tmp, opener=fake_429)
            self.assertTrue(ctx.exception.fatal)

    def test_harness_and_check_recognize_openai_plan_backend(self):
        b = harness.backend('openai-plan')
        self.assertEqual(b['style'], 'openai-plan')
        self.assertEqual(harness.surface('openai-plan'), 'api:openai-plan')
        self.assertEqual(harness.billing('openai-plan'), 'subscription_sharing')
        self.assertEqual(harness.tool_access('openai-plan'), 'none')
        self.assertEqual(check.vendor_of('openai-plan'), 'codex')
        self.assertEqual(check.program_of('openai-plan'), 'openai-plan')


if __name__ == '__main__':
    unittest.main()
