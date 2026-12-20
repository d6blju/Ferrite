"""Offline tests using synthetic metadata only. No official test answers needed."""

import contextlib
import hashlib
import io
import json
import tempfile
import unittest
from pathlib import Path

from public_tasks import SPLITS, freeze, load_split, main


class PublicTasksTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.lock = self.root / "tasks.lock"
        self.swe = self.root / "issues.jsonl"
        self.terminal = self.root / "terminal"
        self.terminal.mkdir()
        self.rows = [
            {"instance_id": f"owner__repo-{i}", "repo": "owner/repo",
             "problem_statement": f"Repair public issue number {i}",
             "base_commit": "a" * 40, "test_patch": "hidden-test",
             "patch": "gold-patch", "hints_text": "gold-hint",
             "eval_script": "hidden-verifier", "FAIL_TO_PASS": ["scorer-test"]}
            for i in range(5)
        ]
        self.swe.write_text("\n".join(map(json.dumps, self.rows)), encoding="utf-8")
        self.ops = []
        for i in range(5):
            folder = self.terminal / f"config-{i}"
            folder.mkdir()
            category = "sysadmin" if i < 4 else "unrelated"
            instruction = f"Check fixture {i}."
            (folder / "instruction.md").write_text(instruction, encoding="utf-8")
            (folder / "task.toml").write_text(
                f'[metadata]\ncategory="{category}"\n[verifier]\nsecret="hidden-verifier"',
                encoding="utf-8")
            (folder / "solution").mkdir()
            (folder / "solution" / "solve.sh").write_bytes(b"\xff")
            self.ops.append({"id": folder.name, "instruction": instruction,
                             "category": category, "solution": "gold-patch"})
        self.inputs = {"swe": self.swe, "terminal": self.terminal}
        self.options = {**self.inputs, "swe_revision": "b" * 40, "terminal_revision": "c" * 40,
                        "seed": "ferrite-ci", "counts": (2, 1, 1), "terminal_categories": ["sysadmin"]}

    def test_harbor_and_swe_inputs_are_disjoint_and_projected(self):
        digest = freeze(self.lock, **self.options)
        self.assertEqual(hashlib.sha256(self.lock.read_bytes()).hexdigest(), digest)
        all_ids = set()
        for split, count in zip(SPLITS, (2, 1, 1)):
            tasks = load_split(self.lock, digest, split, **self.inputs)
            self.assertEqual(sum(t["suite"] == "code" for t in tasks), count)
            self.assertEqual(sum(t["suite"] == "ops" for t in tasks), count)
            for task in tasks:
                self.assertNotIn(task["id"], all_ids)
                all_ids.add(task["id"])
                if task["suite"] == "ops":
                    self.assertEqual(task["category"], "sysadmin")
                    self.assertEqual(task["path"], task["task_id"])
                else:
                    self.assertEqual(task["repo"], "owner/repo")
                    self.assertEqual(task["base_commit"], "a" * 40)
            for hidden in ("hidden-test", "hidden-verifier", "gold-patch", "gold-hint", "scorer-test"):
                self.assertNotIn(hidden, json.dumps(tasks))
                self.assertNotIn(hidden, self.lock.read_text())
        self.assertNotIn("problem_statement", self.lock.read_text())
        self.assertNotIn("Repair public", self.lock.read_text())

    def test_equivalent_exports_stable_across_order_and_format(self):
        digest = freeze(self.lock, **self.options)
        self.swe.write_text(json.dumps({"rows": [{"row": r} for r in reversed(self.rows)]}))
        other = self.root / "ops.json"
        other.write_text(json.dumps(list(reversed(self.ops))))
        self.options["terminal"] = other
        second = freeze(self.root / "other.lock", **self.options)
        self.assertEqual(digest, second)
        self.options["seed"] = "different"
        self.assertNotEqual(freeze(self.root / "fresh.lock", **self.options), second)

    def test_verification_requires_pinned_digest_and_rebuilds_splits(self):
        digest = freeze(self.lock, **self.options)
        with self.assertRaises(FileExistsError):
            freeze(self.lock, **self.options)
        with self.assertRaises(ValueError):
            load_split(self.lock, digest, "all", **self.inputs)
        saved = json.loads(self.lock.read_bytes())
        saved["splits"]["dev"][0] = saved["splits"]["test"][0]
        self.lock.write_bytes(json.dumps(saved, separators=(",", ":"), sort_keys=True).encode() + b"\n")
        with self.assertRaisesRegex(ValueError, "fingerprint"):
            load_split(self.lock, digest, "dev", **self.inputs)
        replaced = hashlib.sha256(self.lock.read_bytes()).hexdigest()
        with self.assertRaisesRegex(ValueError, "catalog or split"):
            load_split(self.lock, replaced, "dev", **self.inputs)

    def test_catalog_drift_detected_even_outside_requested_slice(self):
        digest = freeze(self.lock, **self.options)
        (self.terminal / "config-4" / "instruction.md").write_text("new prompt")
        with self.assertRaisesRegex(ValueError, "catalog"):
            load_split(self.lock, digest, "validation", **self.inputs)

    def test_verified_only_and_terminal_only(self):
        for key, revision, dataset in (("swe", "swe_revision", "swe-bench-verified"),
                                       ("terminal", "terminal_revision", "terminal-bench")):
            out = self.root / f"{key}.lock"
            src = {key: self.inputs[key]}
            digest = freeze(out, seed="subset", counts=(1, 1, 1), swe_suite="verified",
                            **src, **{revision: "d" * 40})
            tasks = load_split(out, digest, "validation", **src)
            self.assertEqual([t["dataset"] for t in tasks], [dataset])

    def test_rejects_incomplete_ambiguous_and_unpinned_inputs(self):
        for overrides in ({"swe_revision": "main"}, {"counts": (0, 1, 1)},
                          {"counts": (3, 1, 1)}, {"terminal_categories": ["typo"]}):
            with self.assertRaises(ValueError):
                freeze(self.lock, **{**self.options, **overrides})
        for bad in ({"repo": "../other"}, {"base_commit": "main"}, {"problem_statement": " "},
                    {"instance_id": self.rows[0]["instance_id"]}):
            self.swe.write_text(json.dumps([*self.rows[:-1], {**self.rows[-1], **bad}]))
            with self.assertRaises(ValueError):
                freeze(self.lock, **self.options)
        other = self.root / "bad.json"
        for bad in ({"path": "tasks/../other"}, {"id": "/absolute"},
                    {"instruction": self.ops[0]["instruction"]}):
            other.write_text(json.dumps([*self.ops[:3], {**self.ops[3], **bad}]))
            with self.assertRaises(ValueError):
                freeze(self.lock, terminal=other, terminal_revision="d" * 40,
                       seed="ops", counts=(2, 1, 1))
        self.assertFalse(self.lock.exists())

    def test_cli_outputs_aggregate_only(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            main(["freeze", "--swe", str(self.swe), "--swe-revision", "a" * 40,
                  "--counts", "2,1,1", "--seed", "seed", "--out", str(self.lock)])
        summary = json.loads(out.getvalue())
        self.assertEqual(summary["counts"], {"dev": 2, "validation": 1, "test": 1})
        self.assertEqual(set(summary), {"sha256", "counts"})
        verify = io.StringIO()
        with contextlib.redirect_stdout(verify):
            main(["verify", "--lock", str(self.lock), "--swe", str(self.swe),
                  "--sha256", summary["sha256"]])
        self.assertEqual(verify.getvalue(), out.getvalue())


if __name__ == "__main__":
    unittest.main()
