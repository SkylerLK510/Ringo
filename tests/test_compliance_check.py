"""Compliance and vendor-access static & unit checks (zero model calls)."""
import os
from pathlib import Path
import sys
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / 'src'))

import turnrun_native
import turnrun_native_bridge


BANNED_ENDPOINTS = (
    'api.anthropic.com' + '/api/oauth/usage',
    'chatgpt.com' + '/backend-api/wham/usage',
    'agy usage',
)


class ComplianceStaticRegressionTest(unittest.TestCase):
    def test_no_undocumented_vendor_usage_endpoints_in_runtime(self):
        """Runtime Rust and Python code must never call undocumented vendor usage endpoints."""
        roots = [REPO / 'cli' / 'src', REPO / 'src']
        hits = []
        for root in roots:
            if not root.exists():
                continue
            for path in sorted(root.rglob('*')):
                if not path.is_file() or path.suffix not in {'.rs', '.py'}:
                    continue
                text = path.read_text(encoding='utf-8', errors='replace')
                for needle in BANNED_ENDPOINTS:
                    if needle in text:
                        hits.append((str(path.relative_to(REPO)), needle))
        self.assertEqual(hits, [], f'Found banned undocumented usage endpoint(s): {hits}')

    def test_vendor_access_doc_exists_with_official_links(self):
        doc = REPO / 'docs' / 'reference' / 'VENDOR-ACCESS.md'
        self.assertTrue(doc.is_file(), 'docs/reference/VENDOR-ACCESS.md must exist')
        text = doc.read_text(encoding='utf-8')
        for expected in (
            'support.claude.com/en/articles/15036540',
            'code.claude.com/docs/en/legal-and-compliance',
            'help.openai.com/en/articles/11369540',
            'antigravity.google/terms/',
            'ask_agent',
            'gateway',
            'review_pipeline',
            'eval_harness',
            'local_worker',
            'get_usage',
            'account/rateLimits/read',
            'auth.json',
        ):
            self.assertIn(expected, text)


class CredentialPayerTest(unittest.TestCase):
    def test_credential_payer_classification(self):
        self.assertEqual(turnrun_native.credential_payer('sk-ant-api03-test'), 'api_key')
        self.assertEqual(turnrun_native.credential_payer('sk-ant-oat01-test'), 'oauth')
        self.assertEqual(turnrun_native.credential_payer('sk-ant-oat01-test', offline=True), 'local')
        self.assertEqual(turnrun_native.credential_payer('other-token'), 'unknown')
        self.assertEqual(turnrun_native.credential_payer(''), 'unknown')

    def test_native_broker_uses_eval_credential_and_bridge_routes_api_key(self):
        self.assertIs(turnrun_native.NativeBroker.credential, turnrun_native.eval_credential)
        api_env = turnrun_native_bridge.environment('sk-ant-api03-example', 'local-proxy')
        self.assertEqual(api_env.get('ANTHROPIC_API_KEY'), 'sk-ant-api03-example')
        self.assertNotIn('CLAUDE_CODE_OAUTH_TOKEN', api_env)
        oat_env = turnrun_native_bridge.environment('sk-ant-oat01-example', 'local-proxy')
        self.assertEqual(oat_env.get('CLAUDE_CODE_OAUTH_TOKEN'), 'sk-ant-oat01-example')
        self.assertNotIn('ANTHROPIC_API_KEY', oat_env)

    def test_eval_credential_uses_the_env_api_key_only_when_asked(self):
        key = 'sk-ant-api03-examplekey12345'
        self.assertEqual(
            turnrun_native.eval_credential(turnrun_native.API_KEY_FROM_ENV, env={'ANTHROPIC_API_KEY': key}),
            key,
        )
        with self.assertRaises(ValueError):
            turnrun_native.eval_credential(turnrun_native.API_KEY_FROM_ENV, env={})
        # No token file and no opt-in: refused, even with a key in the environment (no silent API billing).
        with self.assertRaises(ValueError) as ctx:
            turnrun_native.eval_credential(None, env={'ANTHROPIC_API_KEY': key})
        self.assertIn('--api-key-from-env', str(ctx.exception))

    @unittest.skipIf(os.name == 'nt', 'POSIX 0600 file modes are not enforced on Windows')
    def test_eval_credential_file_validation_and_mode(self):
        key = 'sk-ant-api03-examplekey12345'
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / 'cred.txt'
            p.write_text(key + '\n', encoding='utf-8')
            os.chmod(p, 0o600)
            self.assertEqual(turnrun_native.eval_credential(p), key)

            oat = 'sk-ant-oat01-exampletoken12345'
            p.write_text(oat + '\n', encoding='utf-8')
            self.assertEqual(turnrun_native.eval_credential(p), oat)

            p.write_text('not-a-valid-key\n', encoding='utf-8')
            with self.assertRaises(ValueError):
                turnrun_native.eval_credential(p)

            p.write_text(key + '\n', encoding='utf-8')
            os.chmod(p, 0o644)
            with self.assertRaises(ValueError):
                turnrun_native.eval_credential(p)


if __name__ == '__main__':
    unittest.main()
