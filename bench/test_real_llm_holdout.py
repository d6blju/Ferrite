"""Check that each held-out task detects the original bug and accepts the repo fix."""

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from real_llm_holdout import HOLDOUT, with_public_tests


class HoldoutChecks(unittest.TestCase):
    def test_failed_pair_cannot_create_an_acceptance_win(self):
        from real_llm_bench import result, summarize_suite
        def arm(turns, passed):
            return result(turns, turns * 100, 0, 20, 0.1, 1, passed, "Completed", "")

        rows = [
            {"suite": "holdout", "baseline": arm(7, True), "ferrite": arm(17, True)},
            {"suite": "holdout", "baseline": arm(64, False), "ferrite": arm(15, False)},
        ]
        report = summarize_suite(rows, "holdout", 0.4, 0.3, HOLDOUT)
        self.assertTrue(report["aggregate_target_met"])
        self.assertFalse(report["acceptance_met"])
        self.assertEqual(report["both_passed"]["pairs"], 1)
        self.assertLess(report["both_passed"]["input_token_reduction"], 0)
        partial = summarize_suite(rows[1:], "holdout", 0.4, 0.3, HOLDOUT)
        self.assertIsNone(partial["acceptance_met"])
        self.assertIsNone(partial["both_passed"]["turn_reduction"])

    def test_frozen_sources_fail_and_current_sources_pass(self):
        for task in HOLDOUT:
            with self.subTest(task=task["id"]), tempfile.TemporaryDirectory() as ws:
                task["setup"](ws)
                self.assertFalse(Path(ws, "test_regression.py").exists())
                self.assertFalse(task["verify"](ws, "done"))
                self.assertTrue(task["verify"](Path(__file__).resolve().parent, ""))

    def test_public_reproducer_and_independent_grading(self):
        for task in HOLDOUT:
            with self.subTest(task=task["id"]), tempfile.TemporaryDirectory() as ws:
                variant = with_public_tests(task)
                variant["setup"](ws)
                result = subprocess.run(
                    [sys.executable, "-B", "-m", "unittest", "-v", "test_regression"],
                    cwd=ws, capture_output=True, text=True, timeout=15,
                )
                self.assertIn("AssertionError", result.stderr)
                self.assertFalse(variant["verify"](ws, "done"))
                for name in ("real_llm_bench.py", "real_llm_cases.py", "real_llm_holdout.py"):
                    shutil.copyfile(Path(__file__).with_name(name), Path(ws, name))
                self.assertTrue(variant["verify"](ws, ""))
                Path(ws, "test_regression.py").write_text("")
                self.assertFalse(variant["verify"](ws, "done"))

    def test_passing_public_tests_alone_does_not_pass_grading(self):
        task = next(t for t in HOLDOUT if t["id"] == "holdout_02_disk_units")
        variant = with_public_tests(task)
        with tempfile.TemporaryDirectory() as ws:
            variant["setup"](ws)
            # Deliberately incomplete solution, only handles the public positives.
            Path(ws, "real_llm_cases.py").write_text(
                "def verify_ops_02_disk_hog(ws, text):\n"
                "    return text.endswith(('4.0 MiB', '4194304'))\n"
            )
            subprocess.run([sys.executable, "-B", "-m", "unittest", "test_regression"],
                           cwd=ws, check=True, capture_output=True, timeout=15)
            self.assertFalse(variant["verify"](ws, "done"))


if __name__ == "__main__":
    unittest.main()
