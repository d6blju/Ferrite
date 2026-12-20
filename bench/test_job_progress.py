import base64
from pathlib import Path
import os
import tempfile
import unittest

import p0_actions
from p0_progress import Progress


class JobProgressTests(unittest.TestCase):
    def test_risk_timing_not_inferred_from_duration(self):
        from audit_ablation import risk_counts
        event = dict(kind="exec", policy="r2_foreground", status="ok", declared="R0",
                     classified="R2", effective="R2", grace_s=0, ms=3500)
        short = dict(event, policy="async_eligible", classified="R0", effective="R0", grace_s=15)
        counts = risk_counts([event, short, dict(event, status="spawned", ms=0)])
        self.assertEqual((counts["long_r2_foreground"], counts["long_below_grace"]), (1, 1))
        self.assertEqual((counts["R2"], counts["raised"], counts["long_raised"]), (1, 1, 1))
        with self.assertRaises(ValueError):
            risk_counts([dict(event, effective="R0")])

    def test_out_of_order_completion(self):
        events = [
            ("LlmRequest", "turn=1 in=20 cached=0"),
            ("LlmResponse", "turn=1 out=4 text=exec R0 tail -f file"),
            ("StepBegin", "seq=1 risk=R0 cmd=tail -f file"),
            ("LlmRequest", "turn=2 in=30 cached=10"),
            ("LlmResponse", "turn=2 out=5 text=read other"),
            ("StepBegin", "seq=2 risk=R0 cmd=read other"),
            ("StepEnd", "seq=2 outcome=ok rc=Some(0) handle=None digest=read"),
            ("StepEnd", "seq=1 outcome=E:TIMEOUT rc=None handle=None digest=partial"),
        ]
        rows = p0_actions.ferrite([dict(seq=i,kind=k,detail=v)
                                   for i,(k,v) in enumerate(events)], "dsl", "Running")
        self.assertEqual([(t["action"], t["outcome"]) for t in rows],
                         [("exec", "timeout"), ("read", "ok")])
        self.assertEqual(sum(t["output_tokens"] for t in rows), 9)


@unittest.skipUnless(hasattr(os, "O_NOFOLLOW"), "Linux isolated worker")
class SnapshotTests(unittest.TestCase):
    def test_only_complete_anonymous_records_can_leave_worker(self):
        import json
        from p0_progress import collect_commands

        row = dict(kind="exec", command="a"*64, status="spawned", rc=None, ms=1,
                   changed=None, before="f"*64, after="", result=None)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "events")
            current = dict(row, declared="R0", classified="R2", effective="R2",
                           policy="r2_foreground", reason="r2_foreground", grace_s=0)
            path.write_text("\n".join(map(json.dumps, [row, current, dict(current, reason="secret"),
                                                      dict(current, declared="private"), dict(row, raw="secret"),
                                                      dict(row, command="secret")])) + '\n{"raw":')
            output = []
            collect_commands(path, output)
            self.assertEqual(output, [row, current])

    def test_checkpoint_is_not_substituted_for_deleted_submission(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "artifact")
            observer = Progress(path)
            observer.thread.start()
            path.write_bytes(b"v1")
            observer.sample()
            observer.sample()
            path.write_bytes(b"v2")
            observer.sample()
            path.unlink()
            final, snapshot = observer.finish()
            self.assertIsNone(final)
            self.assertEqual(snapshot["changes"], 2)
            self.assertEqual(base64.b64decode(snapshot["saved"]), b"v2")

    def test_refuse_symlinks_fifo_and_oversized_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "artifact")
            observer = Progress(path, limit=10)
            src = Path(tmp, "original")
            src.write_bytes(b"data")
            path.symlink_to(src)
            self.assertIsNone(observer.read())
            path.unlink()
            os.mkfifo(path)
            self.assertIsNone(observer.read())
            path.unlink()
            path.write_bytes(b"x" * 11)
            self.assertIsNone(observer.read())
