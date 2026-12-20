"""Offline unit tests for `ringo report` redacted vendor bug reports."""
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.parse
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / 'src'))

import report


class TestVendorBugReports(unittest.TestCase):
    def test_redacts_secrets_emails_paths_and_usernames(self):
        raw = (
            "Error in /Users/alice/secret-repo/app.py for alice@example.com "
            "with sk-ant-1234567890abcdef and sk-proj-abcdef123456789012345 "
            "and ghp_1234567890abcdef1234567890 and Bearer mysecrettoken123456 "
            "and eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123456789 "
            "OPENAI_API_KEY=sk_live_abcdefghijklmnopqrstuv "
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY "
            "{\"password\": \"jsonsecretvalue\"} "
            "api key: spacedsecret999 "
            "DB_PASSWORD=\"my secret phrase\" "
            "postgres://admin:superpass@db:5432/prod "
            "C:\\\\Users\\\\jane\\\\app.py /Users/Jane Doe/x /opt/corp/secret/cfg.yml "
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----"
        )
        redacted, count = report.redact_text(raw, repo='/Users/alice/secret-repo', extra_terms=['alice'])
        self.assertGreaterEqual(count, 14)
        for leak in (
            'alice',
            'example.com',
            'sk-ant-',
            'sk-proj-',
            'sk_live_',
            'ghp_',
            'mysecrettoken123456',
            'eyJhbGciOiJIUzI1NiJ9',
            '/Users/alice',
            'my secret phrase',
            'superpass',
            'MIIEowIBAAKCAQEA',
            'wJalrXUtnFEMI',
            'jsonsecretvalue',
            'spacedsecret999',
            'jane',
            'Jane Doe',
            '/opt/corp/secret/cfg.yml',
        ):
            self.assertNotIn(leak, redacted)
        self.assertIn('<repo>', redacted)
        self.assertIn('<redacted-email>', redacted)
        self.assertIn('<redacted-token>', redacted)
        self.assertIn('<redacted-private-key>', redacted)
        self.assertIn('<redacted-creds>@', redacted)
        self.assertIn('<home>/x', redacted)
        self.assertIn('<path>', redacted)

    def test_home_paths_never_swallow_the_next_line(self):
        redacted, _ = report.redact_text('cwd /home/jane\nFAILED tests/test_api.py::test_x\n/Users/Jane Doe/proj/a.py')
        self.assertIn('FAILED tests/test_api.py::test_x', redacted)
        self.assertIn('<home>/proj/a.py', redacted)
        self.assertNotIn('jane', redacted.lower())

    def test_diagnostics_named_like_secrets_are_kept(self):
        raw = 'input_tokens: 12345 max_tokens=4096 token: expired credentials: missing Tokenizer: loaded'
        redacted, count = report.redact_text(raw)
        self.assertEqual((redacted, count), (raw, 0))
        redacted, _ = report.redact_text('token=abcd1234efgh "password": "x"')
        self.assertNotIn('abcd1234efgh', redacted)
        self.assertNotIn('"x"', redacted)

    def test_redaction_is_linear_on_long_keyword_runs(self):
        import time
        start = time.monotonic()
        report.redact_text('token-' * (report.MAX_PRE_REDACT_CHARS // 6))
        self.assertLess(time.monotonic() - start, 2.0)

    def test_redaction_runs_before_truncation_boundary(self):
        # Place a secret right across the MAX_TAIL_CHARS boundary from the end.
        secret = 'OPENAI_API_KEY=verysecretboundaryvalue12345'
        padding = 'a' * (report.MAX_TAIL_CHARS - 12)
        receipt = {
            'schema': 'ringo.check/2',
            'repo': '/Users/alice/app',
            'author': 'claude',
            'verdict': 'not_done',
            'checks': [{'index': 1, 'passed': False, 'exit_code': 1, 'output_tail': f'prefix {secret} {padding}'}],
            'review': {'status': 'skipped', 'findings': []},
        }
        out = report.build_report(receipt, cli_version='claude 2.1.0')
        self.assertNotIn('verysecretboundaryvalue12345', out['draft_markdown'])
        self.assertNotIn('(no output)', out['draft_markdown'])

    def test_path_traversal_confinement(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / 'checks'
            base.mkdir()
            outside = Path(tmp) / 'receipt.json'
            outside.write_text('{}', encoding='utf-8')
            with self.assertRaises(ValueError):
                report.resolve_receipt_path('../receipt.json', checks_dir=base)
            with self.assertRaises(ValueError):
                report.resolve_receipt_path(str(outside), checks_dir=base)

            valid = base / '20261219T000000Z-1' / 'receipt.json'
            valid.parent.mkdir()
            valid.write_text('{}', encoding='utf-8')
            self.assertEqual(report.resolve_receipt_path('20261219T000000Z-1', checks_dir=base), valid.resolve())
            self.assertEqual(report.resolve_receipt_path('last', checks_dir=base), valid.resolve())

    def test_allowlist_projection_strips_extra_fields_and_caps_url(self):
        receipt = {
            'schema': 'ringo.check/2',
            'repo': '/Users/bob/private-app',
            'author': 'claude',
            'author_model': 'claude-sonnet',
            'task_kind': 'code',
            'verdict': 'needs_attention',
            'reason': 'review found 1 defect',
            'cross_vendor': True,
            'secret_file_contents': 'TOP_SECRET_SOURCE_CODE_DO_NOT_LEAK',
            'reviewer': {'backend': 'codex-chatgpt', 'vendor': 'codex'},
            'checks': [{'index': 1, 'name': 'pytest', 'passed': False, 'exit_code': 1,
                        'output_tail': 'FAILED /Users/bob/private-app/auth.py token=supersecret999 ' + ('x' * 5000)}],
            'review': {'status': 'ok', 'findings': [
                {'n': 1, 'severity': 'high', 'title': 'Null dereference on empty token', 'summary': 'bob@corp.com'}
            ]},
        }
        out = report.build_report(receipt, cli_version='claude 2.1.0')
        self.assertNotIn('TOP_SECRET_SOURCE_CODE_DO_NOT_LEAK', out['draft_markdown'])
        self.assertNotIn('bob@corp.com', out['draft_markdown'])
        self.assertNotIn('supersecret999', out['draft_markdown'])
        self.assertNotIn('/Users/bob/private-app', out['draft_markdown'])
        self.assertNotIn('(no output)', out['draft_markdown'])
        self.assertIn('Null dereference on empty token', out['draft_markdown'])
        self.assertIn('review the tail before posting', out['draft_markdown'])
        parsed = urllib.parse.urlsplit(out['tracker_url'])
        self.assertEqual(parsed.scheme, 'https')
        self.assertEqual(parsed.hostname, 'github.com')
        self.assertEqual(parsed.path, '/anthropics/claude-code/issues/new')
        self.assertLessEqual(len(out['tracker_url']), report.MAX_URL_LEN)

    def test_open_validates_https_allowlist_and_cli_json(self):
        bad_scheme = urllib.parse.urlunsplit(('http', 'github.com', '/anthropics/claude-code/issues/new', '', ''))
        bad_host = urllib.parse.urlunsplit(('https', 'evil.example', '/issues/new', '', ''))
        with self.assertRaises(ValueError):
            report.open_tracker_url(bad_scheme)
        with self.assertRaises(ValueError):
            report.open_tracker_url(bad_host)

        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            run_dir = state / 'checks' / 'run1'
            run_dir.mkdir(parents=True)
            (run_dir / 'receipt.json').write_text(json.dumps({
                'schema': 'ringo.check/2',
                'repo': '/Users/alice/app',
                'author': 'codex',
                'verdict': 'not_done',
                'reason': 'check failed',
                'checks': [{'index': 1, 'passed': False, 'exit_code': 1, 'output_tail': 'AssertionError: boom'}],
                'review': {'status': 'skipped', 'findings': []},
            }), encoding='utf-8')
            old = os.environ.get('RINGO_RELEASE_HOME')
            os.environ['RINGO_RELEASE_HOME'] = str(state)
            try:
                buf = io.StringIO()
                with mock.patch.object(report, 'detect_cli_version', return_value='codex 0.9.0'), \
                     mock.patch.object(report.webbrowser, 'open', return_value=True) as m_open, \
                     redirect_stdout(buf):
                    rc = report.main(['run1', '--json', '--open'])
                self.assertEqual(rc, 0)
                payload = json.loads(buf.getvalue())
                self.assertEqual(payload['vendor'], 'codex')
                self.assertIn('AssertionError: boom', payload['draft_markdown'])
                parsed = urllib.parse.urlsplit(payload['tracker_url'])
                self.assertEqual(parsed.scheme, 'https')
                self.assertEqual(parsed.hostname, 'github.com')
                self.assertEqual(parsed.path, '/openai/codex/issues/new')
                m_open.assert_called_once_with(payload['tracker_url'])
            finally:
                if old is None:
                    os.environ.pop('RINGO_RELEASE_HOME', None)
                else:
                    os.environ['RINGO_RELEASE_HOME'] = old


if __name__ == '__main__':
    unittest.main()
