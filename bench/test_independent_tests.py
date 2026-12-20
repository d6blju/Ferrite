"""Offline checks for the opt-in, independently generated holdout variant."""
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

from independent_tests import derive_cases, generate, load_cases, render
from real_llm_holdout import HOLDOUT, SOURCE_COMMIT


TIMELINE, DISK = HOLDOUT
LOG = "[3] LlmRequest turn=1 in=9 cached=1\n[4] LlmResponse turn=1 out=2 text=ok"
FILE = "stale-heapdump.bin "
EXAMPLES = {
    TIMELINE["id"]: [[LOG, [1, 9, 1, 2]], [LOG.replace("turn=1", "turn=9"), "ValueError"]],
    DISK["id"]: [[FILE + "4194304", True], [FILE + "4 MiB", True], [FILE + "4 MB", False]],
}


class IndependentTests(unittest.TestCase):
    def test_review_sees_observations_without_grader_or_reference(self):
        calls = []

        def complete(messages):
            calls.append(messages)
            content = json.dumps({"cases": EXAMPLES[TIMELINE["id"]]})
            return {"usage": {"prompt_tokens": 120, "completion_tokens": 30},
                    "choices": [{"message": {"content": content}}]}

        history = generate(TIMELINE, complete)
        self.assertEqual([h["stage"] for h in history], ["design", "review"])
        self.assertEqual([len(m) for m in calls], [2, 2])
        self.assertNotIn("observed", calls[0][1]["content"])
        self.assertIn("observed", calls[1][1]["content"])
        for messages in calls:
            prompt = messages[1]["content"]
            self.assertIn("def parse_ferrite_timeline_usage", prompt)
            self.assertNotIn("def req(n)", prompt)
            self.assertNotIn("TimelineRegression", prompt)
            self.assertNotIn("min(requests)", prompt)

    def test_wrong_expectation_is_not_copied_and_missing_control_fails(self):
        rows = derive_cases(DISK, EXAMPLES[DISK["id"]])
        self.assertNotIn([FILE + "4 MB", False], rows)
        with self.assertRaises(ValueError):
            derive_cases(DISK, [[FILE + "123456", True], [FILE + "1 MB", False]])

    def test_model_data_never_becomes_executable_code(self):
        literal = "x'); raise Exception('injected') #"
        source = render(DISK["id"], [[literal, False], ["ok", True]])
        self.assertIn(ascii(literal), source)
        compile(source, "test_regression.py", "exec")
        for invalid in (1, "True", {}, ["x"]):
            with self.assertRaises(ValueError):
                render(DISK["id"], [["a", True], ["b", invalid]])

    def test_suite_is_frozen_reproducible_and_strict(self):
        packet = {"fixture_commit": SOURCE_COMMIT, "tasks": {
            k: [{"stage": "design"}, {"stage": "review", "cases": v}] for k, v in EXAMPLES.items()
        }}
        with tempfile.TemporaryDirectory() as root:
            path = Path(root, "suite.json")
            path.write_bytes(json.dumps(packet).encode())
            tasks, digest = load_cases(path)
            with patch("independent_tests.check_python", return_value=False):
                with self.assertRaisesRegex(ValueError, "reference implementation"):
                    load_cases(path)
            self.assertEqual(digest, load_cases(path)[1])
            fingerprint = hashlib.sha256(path.read_bytes())
            for task in tasks:
                with self.subTest(task=task["id"]), tempfile.TemporaryDirectory() as ws:
                    task["setup"](ws)
                    script = Path(ws, "test_regression.py")
                    fingerprint.update(script.read_bytes())
                    failed = subprocess.run([sys.executable, "-B", "-m", "unittest", "test_regression"],
                                            cwd=ws, capture_output=True, timeout=15)
                    self.assertIn(b"AssertionError", failed.stderr)
                    for name in ("real_llm_bench.py", "real_llm_cases.py", "real_llm_holdout.py"):
                        shutil.copyfile(Path(__file__).with_name(name), Path(ws, name))
                    self.assertTrue(task["verify"](ws, ""))
                    script.write_bytes(b"")
                    self.assertFalse(task["verify"](ws, ""))
            self.assertEqual(fingerprint.hexdigest(), digest)


if __name__ == "__main__":
    unittest.main()
