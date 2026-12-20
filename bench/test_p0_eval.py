import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import p0_eval as ev
import p0_public as bridge
from audit_smoke import audit


def usage(passed=True):
    return dict(prompt_tokens=100, cached_tokens=60, output_tokens=10,
                turns=2, elapsed_s=.3, passed=passed)


class ScoreTests(unittest.TestCase):
    def setUp(self):
        self.tasks = [{"id": "x", "suite": "ops"}, {"id": "y", "suite": "code"}]
        self.spec = ev.plan(self.tasks, rates=[1, .1, 3], split="test", lock="abc", arms="BCD")
        self.jobs = list(ev.schedule(self.spec))
        self.rows = [ev.record(self.spec, j, usage(j[2] != "C" and j[1] != 1)) for j in self.jobs]

    def test_cost_includes_failures_and_output(self):
        report = ev.summarize(self.spec, self.rows)
        self.assertNotIn("per_case", report)
        self.assertNotIn("x", report["suites"])
        b = report["overall"]["all"]["B"]
        self.assertEqual((b["attempts"], b["solved"]), (6, 4))
        self.assertAlmostEqual(b["usd_per_solve"], (40+6+30) * 6 / (4 * 1e6))
        self.assertIsNone(report["overall"]["all"]["C"]["usd_per_solve"])
        self.assertEqual(report["overall"]["common_success"], {})

    def test_native_schedule_and_legacy(self):
        default_plan = ev.plan(self.tasks, rates=[1, 0, 2])
        self.assertEqual(default_plan["arms"], "BC")
        self.assertEqual(default_plan["output_limit"], 4096)
        legacy_plan = ev.plan(self.tasks, rates=[1, 0, 2], split="dev", lock="abc",
                              build="p0-20261214-bc", output_limit=1024)
        self.assertEqual(legacy_plan["output_limit"], 1024)
        spec = ev.plan(self.tasks[:1], rates=[1, 0, 2], arms="B,C1,C2")
        self.assertEqual([j[2] for j in ev.schedule(spec)], ["B", "C1", "C2", "C1", "C2", "B", "C2", "B", "C1"])
        with patch.object(ev.base, "run_ferrite_scenario", return_value=usage()) as run:
            for arm in ("C1", "C2", "C", "D"):
                ev.trial({}, arm, "m", "url", "", "bin")
                self.assertEqual(run.call_args.kwargs["sync_exec"], arm == "C1")
                self.assertEqual(run.call_args.kwargs["background_after_secs"], 2 if arm == "C2" else None)
                self.assertEqual(run.call_args.kwargs["tool_mode"], "dsl" if arm == "D" else "native")

    def test_rotation_and_strict_complete_matrix(self):
        self.assertEqual("".join(k[2] for k in self.jobs[::6]), "BCD")
        self.assertEqual(len(set(self.jobs)), 18)
        for bad in [self.rows[:-1], self.rows+[self.rows[1]],
                    [dict(self.rows[0], plan="other")]+self.rows[1:],
                    [dict(self.rows[0], cached_tokens=101)]+self.rows[1:],
                    [dict(self.rows[0], passed=1)]+self.rows[1:]]:
            with self.assertRaises(ValueError):
                ev.summarize(self.spec, bad)
        with self.assertRaises(ValueError):
            ev.plan(self.tasks, rates=[1, 0, 2], repeats=1)

    def test_validated_receipts_drop_traces(self):
        r = ev.record(self.spec, self.jobs[0], dict(usage(), summary="secret", timeline="private"))
        self.assertEqual(set(r), {"plan", "case", "arm", "repeat", *ev.FIELDS})
        self.assertNotIn("secret", json.dumps(r))

    def test_relay_audit_requires_exact_order_counts_and_usage(self):
        spec = ev.plan(self.tasks[:1], rates=[1, .1, 3], arms="B")
        rows = [ev.record(spec, job, usage()) for job in ev.schedule(spec)]
        run = dict(spec=spec, records=rows, report=ev.summarize(spec, rows),
                   mode="live", thinking="disabled", upstream_models=[spec["model"]])
        line = "usage deepseek-flash " + json.dumps(dict(
            prompt_tokens=50, prompt_cache_hit_tokens=30, prompt_cache_miss_tokens=20,
            completion_tokens=5, total_tokens=55))
        self.assertEqual(audit(run, [line] * 6)["requests"], 6)
        for lines in ([line]*5, [line]*7, [line.replace("flash", "other")]*6,
                      [line.replace("55", "56")]*6):
            with self.assertRaises(ValueError):
                audit(run, lines)
        with self.assertRaises(ValueError):
            audit(dict(run, records=rows[::-1]), [line]*6)


class PublicTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.result = self.root / "result"
        self.task = dict(id="terminal-bench/x", suite="ops", goal="public", task_id="x",
                         dataset="terminal-bench", revision="a"*40, solution="never show")
        self.worker = patch("p0_eval.trial", return_value=usage()).start()
        self.addCleanup(patch.stopall)

    def execute(self):
        self.spec = ev.plan([self.task], rates=[1, .1, 3], split="test", lock="abc")
        self.ticket = bridge.make_ticket(self.spec, [self.task], 0)
        self.assertNotIn("solution", self.ticket)
        self.assertNotIn("public", json.dumps(self.spec))
        return bridge.run_worker(self.ticket, self.root, "http://localhost", "/opt/bin")

    def test_terminal_grade_requires_external_evidence(self):
        attempt = self.execute()
        self.assertNotIn("passed", attempt["usage"])
        for reward in ("0", "1"):
            self.result.write_text(reward)
            row = bridge.grade(self.spec, self.ticket, attempt, self.result)
            self.assertEqual(row["passed"], reward == "1")
        self.result.write_text("done")
        with self.assertRaises(ValueError):
            bridge.grade(self.spec, self.ticket, attempt, self.result)
        with self.assertRaises(ValueError):
            bridge.grade(self.spec, self.ticket, dict(attempt, plan="bad"), self.result)
        self.result.write_text("1")
        with self.assertRaises(ValueError):
            bridge.grade(self.spec, dict(self.ticket, task_id="other"), attempt, self.result)

    @unittest.skipUnless(shutil.which("git"), "SWE checkout requires git")
    def test_swe_clean_checkout_to_prediction_and_official_grade(self):
        def git(*args):
            return subprocess.check_output(["git", "-C", str(self.root), *args], stderr=subprocess.PIPE)
        git("init")
        source = self.root / "calc.py"
        source.write_text("x = 1\n")
        git("add", "calc.py")
        git("-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "-m", "seed")
        self.task.update(id="swe-bench-lite/x", dataset="swe-bench-lite", suite="code",
                         base_commit=git("rev-parse", "HEAD").decode().strip(), repo="org/repo")

        def edit(*args, **kwargs):
            source.write_text("x = 2\n")
            (self.root / "new.py").write_text("y = 3\n")
            return usage()
        self.worker.side_effect = edit
        attempt = self.execute()
        diff = bridge.prediction(self.ticket, attempt)["model_patch"]
        self.assertIn("+x = 2", diff)
        self.assertIn("new.py", diff)
        self.result.write_text('{"resolved_ids":["x"]}')
        self.assertTrue(bridge.grade(self.spec, self.ticket, attempt, self.result)["passed"])
        for invalid in ({}, {"error_ids": ["x"]}, {"resolved_ids": ["x"], "unresolved_ids": ["x"]}):
            self.result.write_text(json.dumps(invalid))
            with self.assertRaises(ValueError):
                bridge.grade(self.spec, self.ticket, attempt, self.result)
        with self.assertRaises(ValueError):
            self.execute()


if __name__ == "__main__":
    unittest.main()
