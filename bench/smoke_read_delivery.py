"""Real daemon/CLI P3 replay; deterministic mock actions, not a live model benchmark.

cargo build --bins && python3 bench/smoke_read_delivery.py
Set FERRITE_BIN_DIR when binaries are outside target/debug.
"""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import unittest


BIN = Path(os.environ.get("FERRITE_BIN_DIR",
                          Path(__file__).resolve().parents[1] / "target/debug")).resolve()


def replay(files, actions):
    # A short, unique directory also keeps the Unix socket below sun_path's limit.
    with tempfile.TemporaryDirectory(prefix="fe-read-") as tmp:
        root = Path(tmp)
        ws = root / "ws"
        ws.mkdir()
        for name, body in files.items():
            (ws / name).write_text(body, encoding="utf-8")
        script = root / "mock.txt"
        script.write_text("\n===\n".join([*actions, "done finished"]) + "\n", encoding="utf-8")
        sock = root / "rpc.sock"
        with (root / "daemon.log").open("w+") as log:
            proc = subprocess.Popen(
                [BIN / "ferrited", "--workspace", ws, "--socket", sock,
                 "--data-dir", root / "data", "--llm", "mock", "--mock-script", script],
                cwd=ws, stdout=log, stderr=subprocess.STDOUT)
            try:
                start = time.monotonic()
                while not sock.exists():
                    if proc.poll() is not None or time.monotonic() - start > 8:
                        log.seek(0)
                        raise RuntimeError("daemon not ready: " + log.read())
                    time.sleep(.02)
                def ctl(*args):
                    return subprocess.check_output(
                        [BIN / "ferctl", "--socket", sock, *args], text=True, timeout=15)
                status = ctl("run", "--wait", "Verify source delivery accounting")
                if "status=Completed" not in status:
                    raise RuntimeError(status)
                timeline = ctl("timeline", "t-1")
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        return {int(n): value for n, value in re.findall(
            r"^\[\d+\] StepEnd seq=(\d+) (.*?)(?=^\[\d+\] |\Z)", timeline,
            re.MULTILINE | re.DOTALL)}


class ReadDelivery(unittest.TestCase):
    def test_unkept_read_is_not_seen_but_inline_keep_is(self):
        steps = replay({"one.py": "a = 1\n", "two.py": "b = 2\n"}, [
            "B:max=2,t=5s\n1 read one.py\n2 read two.py @keep\nR",
            "read one.py", "read two.py", "read one.py"])
        self.assertIn("2=", steps[1])
        self.assertNotIn("F:one.py", steps[1])
        self.assertIn("1:a = 1", steps[2])
        self.assertIn("=same F:two.py#v1", steps[3])
        self.assertIn("=same F:one.py#v1", steps[4])

    def test_paged_batch_does_not_erase_prior_inline_range(self):
        steps = replay({"big.py": "".join(f"# line {i}: " + "x"*80 + "\n"
                                           for i in range(120))}, [
            "read big.py range=1-1",
            "B:max=1,t=5s\n1 read big.py @keep\nR",
            "read big.py range=1-1", "read big.py range=2-2"])
        self.assertIn("1=H:m", steps[2])
        self.assertIn("=same F:big.py#v1 L1-1", steps[3])
        self.assertIn("2:# line 1:", steps[4])

    def test_paged_external_change_never_inherits_old_version_coverage(self):
        steps = replay({"mod.py": "v = 1\n", "future.py": "v = 2\n" +
                        "".join(f"# changed {i}: " + "x"*90 + "\n" for i in range(120))}, [
            "read mod.py range=1-1",
            "check test cmd=cp future.py mod.py",
            "read mod.py", "read mod.py range=1-1", "read mod.py range=1-1"])
        self.assertIn("H:m", steps[3])
        self.assertIn("F:mod.py#v2 L1-1\n1:v = 2", steps[4])
        self.assertIn("=same F:mod.py#v2 L1-1", steps[5])


if __name__ == "__main__":
    unittest.main()
