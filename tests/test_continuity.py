"""continuity.py: per-contract status, failure detection and report placement, with a fake command runner."""
import pathsetup  # noqa: F401
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'src', 'ringo'))
import continuity  # noqa: E402


def passing(argv, cwd, timeout):
    """A runner whose every command succeeds and reports each named Rust test as passed."""
    if argv[1:3] == ["-m", "unittest"]:
        return 0, "test_x (m.C.test_x) ... ok\n\nRan 3 tests in 0.1s\n\nOK\n"
    names = argv[argv.index("--") + 1:]
    return 0, "".join(f"test tests::{n} ... ok\n" for n in names) + "test result: ok.\n"


def run(argv, runner):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = continuity.main(argv, runner=runner)
    return code, out.getvalue(), err.getvalue()


class ContinuityTest(unittest.TestCase):
    def test_every_contract_passes_only_when_every_check_does_and_the_report_is_json(self):
        calls = []
        code, out, _ = run([], lambda a, c, t: calls.append(a) or passing(a, c, t))
        self.assertEqual(code, 0)
        report = json.loads(out)
        self.assertEqual(report["status"], "pass")
        self.assertEqual([c["contract"] for c in report["contracts"]], list(continuity.CONTRACTS))
        self.assertTrue(all(c["status"] == "pass" for c in report["contracts"]))
        self.assertEqual(len(calls), sum(len(v) for v in continuity.CONTRACTS.values()))
        for argv in calls:
            self.assertTrue(argv[0] in ("cargo", sys.executable), argv)
            if argv[0] == "cargo":
                self.assertIn("--locked", argv)
                self.assertIn("--offline", argv)
                self.assertIn("--all-features", argv)

    def test_a_failing_exit_fails_its_contract_and_the_run_and_keeps_the_output_tail(self):
        def runner(argv, cwd, timeout):
            if "gate_workflow" in argv:
                return 101, "x" * 10000 + "test tests::review_batches_match_python ... FAILED\n"
            return passing(argv, cwd, timeout)
        code, out, _ = run(["--only", "structure-and-batch-parity", "--only", "scoped-recovery"], runner)
        self.assertEqual(code, 1)
        report = json.loads(out)
        by = {c["contract"]: c for c in report["contracts"]}
        self.assertEqual(report["status"], "fail")
        self.assertEqual(by["scoped-recovery"]["status"], "pass")
        parity = by["structure-and-batch-parity"]
        self.assertEqual(parity["status"], "fail")
        bad = [c for c in parity["checks"] if c["status"] == "fail"]
        self.assertEqual(len(bad), 1)
        self.assertEqual(bad[0]["exit"], 101)
        self.assertEqual(bad[0]["missing"], ["name_relations_match_python", "review_batches_match_python"])
        self.assertLessEqual(len(bad[0]["output_tail"]), continuity.MAX_TAIL)
        self.assertTrue(bad[0]["output_tail"].endswith("FAILED\n"))

    def test_a_named_rust_test_that_did_not_run_fails_even_with_a_zero_exit(self):
        def runner(argv, cwd, timeout):
            if argv[0] == "cargo":
                return 0, "running 0 tests\ntest result: ok. 0 passed\n"
            return passing(argv, cwd, timeout)
        code, out, _ = run(["--only", "owner-correction-and-clear"], runner)
        self.assertEqual(code, 1)
        check = json.loads(out)["contracts"][0]["checks"][0]
        self.assertEqual(check["exit"], 0)
        self.assertEqual(sorted(check["missing"]), sorted(continuity.CONTRACTS["owner-correction-and-clear"][0][2]))

    def test_a_python_run_that_ran_no_tests_fails(self):
        def runner(argv, cwd, timeout):
            if argv[0] == sys.executable:
                return 0, "\nRan 0 tests in 0.0s\n\nNO TESTS RAN\n"
            return passing(argv, cwd, timeout)
        code, out, _ = run(["--only", "structure-and-batch-parity"], runner)
        self.assertEqual(code, 1)
        py = [c for c in json.loads(out)["contracts"][0]["checks"] if c["kind"] == "python"][0]
        self.assertEqual((py["status"], py["ran"]), ("fail", 0))

    def test_a_report_inside_the_repository_is_refused_before_anything_runs(self):
        calls = []
        for path in (os.path.join(continuity.ROOT, "report.json"), os.path.join(continuity.ROOT, "new", "r.json"),
                     continuity.ROOT):
            code, out, err = run(["--report", path], lambda a, c, t: calls.append(a) or passing(a, c, t))
            self.assertEqual((code, out), (2, ""))
            self.assertIn("inside the repository", err)
        self.assertEqual(calls, [])
        self.assertFalse(os.path.exists(os.path.join(continuity.ROOT, "report.json")))

    def test_a_symlink_into_the_repository_is_refused_too(self):
        with tempfile.TemporaryDirectory() as tmp:
            link = os.path.join(tmp, "into-repo")
            os.symlink(continuity.ROOT, link)
            code, _, err = run(["--report", os.path.join(link, "r.json")], passing)
            self.assertEqual(code, 2)
            self.assertIn("inside the repository", err)

    def test_a_report_outside_the_repository_is_written_and_matches_stdout(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "deeper", "report.json")
            code, out, _ = run(["--only", "scoped-recovery", "--report", path], passing)
            self.assertEqual(code, 0)
            with open(path, encoding="utf-8") as f:
                self.assertEqual(f.read(), out)

    def test_the_real_runner_reports_a_missing_program_and_a_timeout_as_failures(self):
        code, out = continuity.run_subprocess(["/nonexistent/continuity-program"], continuity.ROOT, 5)
        self.assertEqual(code, 127)
        self.assertIn("could not start", out)
        code, out = continuity.run_subprocess([sys.executable, "-c", "import time; time.sleep(5)"], continuity.ROOT, 1)
        self.assertEqual(code, 124)
        self.assertIn("timed out", out)

    def test_the_real_runner_returns_a_failing_unittest_exit(self):
        code, out = continuity.run_subprocess([sys.executable, "-m", "unittest", "tests.no_such_module_here"],
                                              continuity.ROOT, 60)
        self.assertNotEqual(code, 0)
        self.assertIsNotNone(continuity.ran_python(out))

    def test_list_runs_nothing(self):
        calls = []
        code, out, _ = run(["--list"], lambda a, c, t: calls.append(a))
        self.assertEqual((code, calls), (0, []))
        self.assertEqual(set(json.loads(out)), set(continuity.CONTRACTS))


if __name__ == "__main__":
    unittest.main()
