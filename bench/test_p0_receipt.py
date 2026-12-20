"""Synthetic controller fixtures. No public tasks, evaluator or model required."""

from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import p0_eval as ev
import p0_public
import p0_receipt as receipt
import audit_public


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.result = Path(tmp.name, "reward.txt")
        self.result.write_bytes(b"1\n")
        self.tasks = [
            {"id": dataset + "/fixture", "suite": suite, "dataset": dataset,
             "goal": "private prompt", "task_id": "fixture", "revision": "a" * 40}
            for dataset, suite in (("terminal-bench", "ops"), ("swe-bench-lite", "code"))
        ]
        self.spec = ev.plan(self.tasks, rates=[0.15, 0.003, 0.6], split="dev", lock="b" * 64)
        self.ticket = p0_public.make_ticket(self.spec, self.tasks, 0)
        self.attempt = self.measure(self.ticket)
        self.issued = receipt.issue(self.spec, self.ticket, "image-1", "grader-1", "run-1")
        self.sealed = receipt.seal(self.issued, self.ticket, self.attempt, self.result)

    @staticmethod
    def measure(ticket):
        return {"plan": ticket["plan"], "job": list(ticket["job"]), "completed": True,
                "usage": {"prompt_tokens": 40, "cached_tokens": 10, "output_tokens": 7,
                          "turns": 1, "elapsed_s": 0.5}}

    def check(self, **changes):
        args = dict(spec=self.spec, ticket=self.ticket, attempt=self.attempt, result_file=self.result,
                    issued=self.issued, sealed=self.sealed)
        return receipt.grade(**{**args, **changes})

    def test_relay_accounting_and_deadline(self):
        root = self.result.parent
        log = root / "relay.jsonl"
        log.write_text("[40,10,7]\n")
        for name, value in {
            "issued": self.issued, "attempt": self.attempt, "sealed": self.sealed,
            "verifier": dict(tests=5, passed=5, reward=1), "inputs": {"f": "hash"},
            "record": self.check(),
            "actions": [dict(turn=1, action="done", outcome="ok", prompt_tokens=40,
                             cached_tokens=10, output_tokens=7)],
        }.items():
            ev.write_new(root / (name + ".json"), value)
        def verify():
            return audit_public.verify_attempt(root, self.spec, self.ticket)
        self.assertTrue(verify()[0]["passed"])
        log.write_text("[40,9,7]\n")
        with self.assertRaises(ValueError):
            verify()
        log.write_text("[40,10,7]\n")
        attempt = dict(self.attempt, deadline=True, completed=False)
        sealed = receipt.seal(self.issued, self.ticket, attempt, self.result)
        for name, value in [("attempt", attempt), ("sealed", sealed),
                            ("record", self.check(attempt=attempt, sealed=sealed))]:
            (root / (name + ".json")).write_text(json.dumps(value))
        row, details = verify()
        self.assertFalse(row["passed"])
        self.assertEqual(row["prompt_tokens"], 40)
        self.assertTrue(details["deadline"])

    def test_binary_grade_and_completion_are_both_required(self):
        self.assertTrue(self.check()["passed"])
        attempt = {**self.attempt, "completed": False}
        sealed = receipt.seal(self.issued, self.ticket, attempt, self.result)
        self.assertFalse(self.check(attempt=attempt, sealed=sealed)["passed"])
        self.result.write_bytes(b"0")
        zero = receipt.seal(self.issued, self.ticket, self.attempt, self.result)
        self.assertFalse(self.check(sealed=zero)["passed"])
        self.result.write_bytes(b"not a binary reward")
        invalid = receipt.seal(self.issued, self.ticket, self.attempt, self.result)
        with self.assertRaises(ValueError):
            self.check(sealed=invalid)

    def test_exact_result_bytes_and_snapshot(self):
        self.result.write_bytes(b"1")
        with self.assertRaises(ValueError):
            self.check()
        self.result.write_bytes(b"1\n")
        grade = p0_public.grade

        def swap(spec, ticket, attempt, snapshot):
            self.result.write_bytes(b"0\n")
            return grade(spec, ticket, attempt, snapshot)

        with patch.object(p0_public, "grade", side_effect=swap):
            self.assertTrue(self.check()["passed"])

    def test_rejects_mixed_jobs_before_scoring(self):
        for index in (1, 6):
            other = p0_public.make_ticket(self.spec, self.tasks, index)
            attempt = self.measure(other)
            with self.assertRaises(ValueError):
                receipt.seal(self.issued, self.ticket, attempt, self.result)
            with self.assertRaises(ValueError):
                self.check(ticket=other, attempt=attempt)
        changed_usage = deepcopy(self.attempt)
        changed_usage["usage"]["turns"] += 1
        for values in [{"attempt": changed_usage},
                       {"ticket": {**self.ticket, "goal": "different"}},
                       {"spec": {**self.spec, "build": "new"}},
                       {"sealed": {**self.sealed, "version": 2}}]:
            with self.assertRaises(ValueError):
                self.check(**values)

    def test_no_cross_environment_grader_or_run_reuse(self):
        for key in ("env_id", "grader_id", "run_id"):
            changed = {**self.issued, key: "other"}
            with self.assertRaises(ValueError):
                receipt.seal(changed, self.ticket, self.attempt, self.result)
            fresh = receipt.issue(self.spec, self.ticket, changed["env_id"],
                                  changed["grader_id"], changed["run_id"])
            with self.assertRaises(ValueError):
                self.check(issued=fresh)
            with self.assertRaises(ValueError):
                self.check(sealed=receipt.seal(fresh, self.ticket, self.attempt, self.result))

    def test_only_dev_and_nonempty_controller_ids(self):
        for split in ("smoke", "validation", "test"):
            spec = {**self.spec, "split": split}
            with self.assertRaises(ValueError):
                self.check(spec=spec)
        with self.assertRaises(ValueError):
            receipt.issue(self.spec, self.ticket, "image", "grader", " ")
        with self.assertRaises(ValueError):
            receipt.issue(self.spec, {**self.ticket, "model": "other"}, "image", "grader", "r")

    def test_swe_prediction_and_evaluator_result_stay_private(self):
        ticket = p0_public.make_ticket(self.spec, self.tasks, 3)
        attempt = self.measure(ticket)
        attempt["prediction"] = {"model_name_or_path": p0_public.prediction_name(ticket),
                                 "instance_id": ticket["task_id"], "model_patch": "private patch"}
        self.result.write_bytes(b'{"resolved_ids":["fixture"],"logs":"private details"}')
        issued = receipt.issue(self.spec, ticket, "img", "grader", "run-2")
        sealed = receipt.seal(issued, ticket, attempt, self.result)
        row = self.check(ticket=ticket, attempt=attempt, issued=issued, sealed=sealed)
        self.assertTrue(row["passed"])
        self.assertNotIn("private", json.dumps([issued, sealed, row]))
        self.assertNotIn("fixture", json.dumps([issued, sealed, row]))
        attempt["prediction"]["model_patch"] = "different patch"
        with self.assertRaises(ValueError):
            self.check(ticket=ticket, attempt=attempt, issued=issued, sealed=sealed)


if __name__ == "__main__":
    unittest.main()
