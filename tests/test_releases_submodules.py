"""Submodule sync helper for release staging."""
from __future__ import annotations

import pathsetup  # noqa: F401
import unittest
from unittest import mock

from pathlib import Path

import releases


class SubmoduleSyncTest(unittest.TestCase):
    def test_missing_gitmodules_is_a_noop(self):
        with mock.patch.object(releases, 'HERE', Path('/tmp/no-such-ringo-checkout')):
            # Force package-shaped path without .gitmodules
            result = releases.sync_submodules(Path('/tmp/no-such-ringo-checkout'))
        self.assertFalse(result['updated'])
        self.assertIn('reason', result)

    def test_checkout_with_gitmodules_runs_git_submodule_update(self):
        root = releases.HERE.parents[1] if releases.HERE.name == 'ringo' else releases.HERE
        if not (root / '.gitmodules').is_file():
            self.skipTest('no .gitmodules in this checkout')
        with mock.patch('subprocess.run') as run:
            run.return_value = mock.Mock(returncode=0, stdout='ok', stderr='')
            result = releases.sync_submodules(releases.HERE)
        self.assertTrue(result['updated'])
        run.assert_called_once()
        args = run.call_args[0][0]
        self.assertEqual(args[:3], ['git', '-C', str(root)])
        self.assertIn('submodule', args)


if __name__ == '__main__':
    unittest.main()
