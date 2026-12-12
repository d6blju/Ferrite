import argparse
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import real_llm_bench

from real_llm_bench import SCENARIOS, summarize_suite, write_report


class SummaryTest(unittest.TestCase):
    @staticmethod
    def arm(turns, tokens, passed=True):
        return {
            "turns": turns, "eff_input_tokens": tokens, "prompt_tokens": tokens,
            "cached_tokens": 0, "uncached_tokens": tokens, "output_tokens": 0,
            "elapsed_s": 0, "passed": passed,
        }

    def sample(self):
        ops = [sc["id"] for sc in SCENARIOS if sc["suite"] == "ops"]
        reference = [10, 3, 64, 5, 3, 4, 4, 4]
        candidate = [2, 2, 2, 4, 4, 2, 3, 3]
        if len(ops) != len(reference):
            raise AssertionError("fixture expects exactly eight ops cases")
        return [
            {"suite": "ops", "id": case, "baseline": self.arm(base, base * 100, i != 2),
             "ferrite": self.arm(new, new * 100)}
            for i, (case, base, new) in enumerate(zip(ops, reference, candidate))
        ]

    def test_failed_control_visible_without_changing_gate(self):
        rows = self.sample()
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "report.json"
            args = argparse.Namespace(provider="deepseek", model="synthetic", cache_weight=0.1,
                                      repeat_limit=3, report=str(path))
            write_report(args, rows)
            ops = json.loads(path.read_text())["suites"]["ops"]
        self.assertTrue(ops["acceptance_met"])
        self.assertEqual(ops["measured_pairs"], 8)
        self.assertAlmostEqual(ops["turn_reduction"], 1 - 22 / 97)
        self.assertEqual(ops["failed_case_ids"]["baseline"], [rows[2]["id"]])
        self.assertEqual(ops["both_passed_sensitivity"]["pairs"], 7)
        self.assertAlmostEqual(ops["both_passed_sensitivity"]["turn_reduction"], 1 - 20 / 33)

    def test_console_keeps_gate_and_labels_the_diagnostic(self):
        rows = {row["id"]: row for row in self.sample()}

        def collect(run, scenario, *_unused):
            arm = "baseline" if run is real_llm_bench.run_baseline_scenario else "ferrite"
            return rows[scenario["id"]][arm]

        with tempfile.TemporaryDirectory() as folder:
            args = ["real_llm_bench.py", "--suite", "ops", "--model", "synthetic",
                    "--report", str(Path(folder) / "report.json")]
            out = io.StringIO()
            with patch.object(real_llm_bench.sys, "argv", args), \
                    patch.dict(real_llm_bench.os.environ, {"DEEPSEEK_API_KEY": "mock-unused"}), \
                    patch.object(real_llm_bench, "check_binaries"), \
                    patch.object(real_llm_bench, "collect_run", side_effect=collect), redirect_stdout(out):
                self.assertEqual(real_llm_bench.main(), 0)
        self.assertIn("acceptance=True", out.getvalue())
        self.assertIn("both-pass sensitivity (7 pairs, not the acceptance gate)", out.getvalue())
        self.assertIn("turn reduction=39.4%", out.getvalue())
        self.assertIn("ops_03_service_audit", out.getvalue())

    def test_duplicate_case_cannot_replace_missing_case(self):
        rows = self.sample()
        rows[0] = rows[1]
        ops = summarize_suite(rows, "ops", 0.6, 0.5)
        self.assertFalse(ops["baseline_complete"])
        self.assertIsNone(ops["acceptance_met"])

    def test_zero_denominator_does_not_crash_or_pass(self):
        rows = self.sample()
        for row in rows:
            row["baseline"] = self.arm(0, 0)
        ops = summarize_suite(rows, "ops", 0.6, 0.5)
        self.assertIsNone(ops["turn_reduction"])
        self.assertIsNone(ops["input_token_reduction"])
        self.assertFalse(ops["acceptance_met"])

    def test_provider_error_is_distinct_from_measured_failed_pair(self):
        rows = self.sample()
        rows[2]["baseline"] = {"error": "mock provider error"}
        ops = summarize_suite(rows, "ops", 0.6, 0.5)
        self.assertEqual(ops["measured_pairs"], 7)
        self.assertEqual(ops["failed_case_ids"]["baseline"], [rows[2]["id"]])
        self.assertIsNone(ops["acceptance_met"])


if __name__ == "__main__":
    unittest.main()
