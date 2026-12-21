"""Offline unit tests for Sign in with ChatGPT (SIWC) OAuth and openai-plan Responses API backend."""
import hashlib
import io
import json
import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest import mock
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


# A throwaway 2048-bit RSA test key: ID tokens in these tests are really RS256-signed, so the signature check runs.
_TEST_N = int(
    'b41d0aaa278a3db0385473fc6c89012c0b5f9308884b6526754e401f5bfabe57e9a6554264f1e472e03bb001ec4471b7e5a86ab0bcb443e99646ed5ba3ec3ea6e31d8190382fb3d7447b869b60405e811d77e7f010a32b3e7aab03b91d5b98cd55ddd21af9c898aa9b36d668f613ca9f93c89040b6d1b6375bc6631d470c9bb78476c873876d6783e378b5a6f1378b46371839c8108a4639115d6e3a644b08477bf147110186da8bfb6f0adef3149746df56a9526eaa6c02fc6e90fa4cd23519f80b42cb83cff521955bf7961687ce1f6484d9b8eaf1dd1e2cc7a5e07d71b655efed156efaf07327befe3e5ac6bc680a02aafa51c932739c6ec90e0b9ce86997', 16)
_TEST_D = int(
    '3276047be17208906b67b5cb1db9509bbf5ffa78a47ec30b0048790c901f72de7c767e628897809272a22650939a25660930a31b7af2e227fa534ac2a6ed542c3b6b13d68cf74862622c5d6d008d682cb24ddaac566cf07ba3b06fed97fd0695589e39f416d10d7c96d9c93e44db0ca4a2a9c948682fdee6298f2e4b909146baaca03d590de88631f163e7f38da50c198b291ee23b6056dc99d792cfc1fa6a7178a3c5cb13aec004a7ff7cf1e9c77c658a49bda4771ae8a9a56af7e73b9daab82464e8e41ff7af5a8a16a677640afbc87e843483771b6e7a235938651944bb9132a8277cbec2085f2a1207f67b0ebec430aa51e056bfa3983d846c0e3f3bc6d1', 16)
_TEST_KID = 'test-kid'


def _int_b64url(value: int) -> str:
    return siwc._b64url(value.to_bytes((value.bit_length() + 7) // 8, 'big'))


TEST_JWKS = [{'kty': 'RSA', 'kid': _TEST_KID, 'use': 'sig', 'alg': 'RS256',
              'n': _int_b64url(_TEST_N), 'e': _int_b64url(65537)}]


def _fake_id_token(claims: dict, header: dict | None = None, *, sign: bool = True) -> str:
    h = siwc._b64url(json.dumps(header or {'alg': 'RS256', 'typ': 'JWT', 'kid': _TEST_KID}).encode('utf-8'))
    p = siwc._b64url(json.dumps(claims).encode('utf-8'))
    if not sign:
        return f'{h}.{p}.' + siwc._b64url(b'forged' * 43)
    size = (_TEST_N.bit_length() + 7) // 8
    tail = siwc._SHA256_DIGEST_INFO + hashlib.sha256(f'{h}.{p}'.encode('ascii')).digest()
    em = b'\x00\x01' + b'\xff' * (size - len(tail) - 3) + b'\x00' + tail
    sig = pow(int.from_bytes(em, 'big'), _TEST_D, _TEST_N).to_bytes(size, 'big')
    return f'{h}.{p}.{siwc._b64url(sig)}'


def _jwks_or(response_for_token_url):
    """An opener that serves TEST_JWKS at JWKS_URL and defers every other request."""
    def opener(req, timeout=30):
        if req.full_url == siwc.JWKS_URL:
            return _FakeResponse(json.dumps({'keys': TEST_JWKS}).encode('utf-8'))
        return response_for_token_url(req, timeout)
    return opener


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
        # Reauthorization: the saved registration is used, and a different one in the callback is refused.
        self.assertEqual(siwc.parse_callback_query('code=abc&state=s1', 's1', fallback_client_id='oaiapp_saved'),
                         ('abc', 'oaiapp_saved'))
        self.assertEqual(siwc.parse_callback_query('code=abc&state=s1&client_id=oaiapp_saved', 's1',
                                                   fallback_client_id='oaiapp_saved'), ('abc', 'oaiapp_saved'))
        with self.assertRaises(siwc.SiwcError) as ctx:
            siwc.parse_callback_query('code=abc&state=s1&client_id=oaiapp_other', 's1', fallback_client_id='oaiapp_saved')
        self.assertIn('different client_id', str(ctx.exception))

    def test_reauthorization_url_uses_issued_client_id_and_omits_agent_name_hint(self):
        common = dict(port=43210, host_id='urn:x', code_challenge='c', state='s', nonce='n')
        first = urllib.parse.parse_qs(urllib.parse.urlsplit(siwc.build_authorize_url(**common)).query)
        self.assertEqual((first['client_id'], first['agent_name_hint']), (['dynamic_agent_client'], ['Ringo']))
        again = urllib.parse.parse_qs(urllib.parse.urlsplit(
            siwc.build_authorize_url(**common, client_id='oaiapp_saved')).query)
        self.assertEqual(again['client_id'], ['oaiapp_saved'])
        self.assertNotIn('agent_name_hint', again)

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
                opener=_jwks_or(fake_opener),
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
        siwc.validate_id_token(_fake_id_token(base), client_id='cid1', jwks=TEST_JWKS, expected_nonce='n1', expected_sub='u1')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base), client_id='cid1', jwks=TEST_JWKS, expected_nonce='wrong')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'iss': 'https://evil.example'}), client_id='cid1', jwks=TEST_JWKS)
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'aud': 'other'}), client_id='cid1', jwks=TEST_JWKS)
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token({**base, 'exp': 100}), client_id='cid1', jwks=TEST_JWKS, now=1000)
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base), client_id='cid1', jwks=TEST_JWKS, expected_sub='u2')
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token(_fake_id_token(base, header={'alg': 'none'}), client_id='cid1', jwks=TEST_JWKS)
        for forged in (_fake_id_token(base, sign=False),
                       _fake_id_token(base, header={'alg': 'HS256', 'kid': _TEST_KID}),
                       _fake_id_token(base, header={'alg': 'RS256', 'kid': 'unknown-kid'})):
            with self.assertRaises(siwc.SiwcError):
                siwc.validate_id_token(forged, client_id='cid1', jwks=TEST_JWKS, expected_nonce='n1')
        tampered = _fake_id_token(base).split('.')
        tampered[1] = siwc._b64url(json.dumps({**base, 'sub': 'attacker'}).encode('utf-8'))
        with self.assertRaises(siwc.SiwcError):
            siwc.validate_id_token('.'.join(tampered), client_id='cid1', jwks=TEST_JWKS)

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
            new_rec = siwc.refresh_tokens(old, state_dir=tmp, opener=_jwks_or(fake_opener))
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

    def test_sse_records_cache_writes_and_ordinary_input(self):
        events = [
            b'data: {"type":"response.output_text.delta","delta":"ok"}\n',
            b'data: {"type":"response.completed","response":{"usage":{"input_tokens":12000,"output_tokens":10,'
            b'"input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000}}}}\n',
        ]
        text, usage = siwc.parse_responses_sse(events)
        self.assertEqual(text, 'ok')
        self.assertEqual(usage, {'input': 1000, 'cache_read': 4000, 'cache_write': 7000, 'output': 10, 'cost_usd': None})

    def test_sse_rejects_inconsistent_cache_write_counts(self):
        events = [
            b'data: {"type":"response.output_text.delta","delta":"ok"}\n',
            b'data: {"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":10,'
            b'"input_tokens_details":{"cached_tokens":80,"cache_write_tokens":30}}}}\n',
        ]
        text, usage = siwc.parse_responses_sse(events)
        self.assertEqual(text, 'ok')
        self.assertIsNone(usage)

    def test_sse_rejects_boolean_cache_write_counts(self):
        for flag in (b'true', b'false'):
            events = [
                b'data: {"type":"response.output_text.delta","delta":"ok"}\n',
                b'data: {"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":10,'
                b'"input_tokens_details":{"cached_tokens":20,"cache_write_tokens":' + flag + b'}}}}\n',
            ]
            text, usage = siwc.parse_responses_sse(events)
            self.assertEqual(text, 'ok')
            self.assertIsNone(usage)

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
                siwc.call_responses('sys', 'msg', model='m', state_dir=tmp, opener=fake_429)
            self.assertTrue(ctx.exception.fatal)

    def test_harness_and_check_recognize_openai_plan_backend(self):
        b = harness.backend('openai-plan')
        self.assertEqual(b['style'], 'openai-plan')
        self.assertEqual(harness.surface('openai-plan'), 'api:openai-plan')
        self.assertEqual(harness.billing('openai-plan'), 'subscription_sharing')
        self.assertEqual(harness.tool_access('openai-plan'), 'none')
        self.assertEqual(check.vendor_of('openai-plan'), 'codex')
        self.assertEqual(check.program_of('openai-plan'), 'openai-plan')



class DefaultModelTests(unittest.TestCase):
    def test_no_model_is_forced(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            env = {'CODEX_HOME': str(home)}
            self.assertIsNone(siwc.default_model(env))
            with mock.patch.dict(os.environ, env), mock.patch.dict(os.environ, {'RINGO_OPENAI_PLAN_MODEL': ''}):
                with self.assertRaises(siwc.SiwcError) as caught:
                    siwc.build_responses_payload('s', 'm')
            self.assertIn('RINGO_OPENAI_PLAN_MODEL', str(caught.exception))
            (home / 'config.toml').write_text('model = "gpt-6.2-sol"\n[profiles.x]\nmodel = "other"\n')
            self.assertEqual(siwc.default_model(env), 'gpt-6.2-sol')
            self.assertEqual(siwc.default_model({**env, 'RINGO_OPENAI_PLAN_MODEL': 'mine'}), 'mine')
            self.assertEqual(siwc.build_responses_payload('s', 'm', model='named')['model'], 'named')

if __name__ == '__main__':
    unittest.main()
