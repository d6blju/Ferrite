"""Out-of-sample maintenance tasks on full, pinned Ferrite source files."""

import hashlib
import os
import subprocess
from functools import lru_cache
from pathlib import Path

from real_llm_cases import check_python


SOURCE_COMMIT = "dca71b7f233cea41f5c957a3ac4e313c3339fd27"
HASHES = {
    "real_llm_bench.py": "fb0656483970cbd1d121225bc9111248ce2cbd98c1bf199667912644c396bfd2",
    "real_llm_cases.py": "0b4d9565dc95cc7332e3aa5a09921de8264d2ca22ed51a75a2f02958345b3f16",
}

# Public reproducers are separate from the frozen, post-run acceptance checks.
PUBLIC_TESTS = {
    "holdout_01_timeline_gap": r'''import unittest
from real_llm_bench import parse_ferrite_timeline_usage as parse


class TimelineRegression(unittest.TestCase):
    def test_mixed_log(self):
        valid = (
            "[10] LlmRequest turn=1 in=32 cached=8\n"
            "[11] LlmResponse turn=1 out=6 text=ok\n"
            "unrelated debug line\n"
        )
        self.assertEqual(parse(valid), (1, 32, 8, 6))
        with self.assertRaises(ValueError, msg="negative turn in otherwise valid log"):
            parse(valid + "[12] LlmRequest turn=-7 in=32 cached=8\n")
        with self.assertRaises(ValueError, msg="missing initial turn"):
            parse(valid.replace("turn=1", "turn=3"))
''',
    "holdout_02_disk_units": '''import unittest
from real_llm_cases import verify_ops_02_disk_hog as verify


class DiskRegression(unittest.TestCase):
    def test_explicit_units(self):
        prefix = "srv/app/cache/stale-heapdump.bin: "
        self.assertTrue(verify(".", prefix + "4.0 MiB"))
        self.assertTrue(verify(".", prefix + "4194304"))
        for size in ("4194304 KiB", "4194304 TB"):
            with self.subTest(size=size):
                self.assertFalse(verify(".", prefix + size), size)
''',
}


def with_public_tests(task):
    """Add reproducible failures without modifying the original task or its grader."""
    return with_regression(task, PUBLIC_TESTS[task["id"]])


def with_regression(task, source):
    def setup(workspace):
        task["setup"](workspace)
        Path(workspace, "test_regression.py").write_bytes(source.encode())

    def verify(workspace, summary):
        test = Path(workspace, "test_regression.py")
        if test.is_symlink() or not test.is_file() or test.read_bytes() != source.encode():
            return False
        return task["verify"](workspace, summary) and check_python(workspace, source + "\nunittest.main()\n")

    return {
        **task,
        "setup": setup,
        "verify": verify,
        "goal": task["goal"] + " Run python3 -m unittest -v test_regression to reproduce the "
                "failure and again after fixing it. Leave test_regression.py unchanged.",
    }


@lru_cache(maxsize=None)
def frozen_source(name):
    directory = os.environ.get("FE_HOLDOUT_SOURCE_DIR")
    if directory:
        data = Path(directory, name).read_bytes()
    else:
        repo = Path(__file__).resolve().parents[1]
        data = subprocess.check_output(["git", "-C", str(repo), "show", f"{SOURCE_COMMIT}:bench/{name}"])
    data = data.replace(b"\r\n", b"\n")
    if hashlib.sha256(data).hexdigest() != HASHES[name]:
        raise ValueError(f"unexpected held-out source for {name}")
    return data


def case(name, goal, files, assertions):
    def setup(workspace):
        for filename in files:
            Path(workspace, filename).write_bytes(frozen_source(filename))

    def verify(workspace, summary):
        return check_python(workspace, assertions)

    return {
        "id": name, "suite": "holdout", "goal": goal, "setup": setup,
        "verify": verify,
    }


HOLDOUT = [
    case(
        "holdout_01_timeline_gap",
        "Fix parse_ferrite_timeline_usage in real_llm_bench.py. Reject a timeline with "
        "a missing whole turn (including the first) or a nonpositive turn, using ValueError. "
        "Turn numbers must cover 1 through N. Preserve valid out-of-order records, unrelated "
        "log lines, usage totals and existing validation. Verify your change.",
        ["real_llm_bench.py", "real_llm_cases.py"],
        r"""
from real_llm_bench import parse_ferrite_timeline_usage as parse
def req(n):
    return f'[{n+8}] LlmRequest turn={n} in=100 cached=20'
def resp(n):
    return f'[{n+9}] LlmResponse turn={n} out=7 text=ok'
assert parse('\n'.join([resp(2), 'debug', req(1), req(2), resp(1)])) == (2, 200, 40, 14)
assert parse(req(1)+'\n'+resp(1)) == (1, 100, 20, 7)
for records in ([req(2), resp(2)], [req(1), resp(1), req(3), resp(3)],
                [req(0), resp(0)], [req(1), resp(1), req(-1), resp(-1)],
                [req(1)], [req(1), resp(1), req(1)],
                [req(1).replace('cached=20', 'cached=101'), resp(1)]):
    try:
        parse('\n'.join(records))
    except ValueError:
        continue
    raise AssertionError(records)
""",
    ),
    case(
        "holdout_02_disk_units",
        "Fix verify_ops_02_disk_hog in real_llm_cases.py. An explicit size unit must be "
        "honored even when its coefficient equals the expected byte count. Accept exact "
        "unitless byte counts and retain the existing tolerance for decimal/binary units, "
        "case-insensitive filename matching, and the filename requirement. Verify your change.",
        ["real_llm_cases.py"],
        """
from real_llm_cases import verify_ops_02_disk_hog as verify
for size in ('4 MiB', '4096 KiB', '4.19 MB', '4194304', '4,194,304 bytes', '3.9 MiB'):
    assert verify('.', 'STALE-HEAPDUMP.BIN is ' + size), size
for size in ('4194304 GiB', '4194304 KB', '4194304 MiB', '3.7 MiB', '4410000 bytes', '41943040'):
    assert not verify('.', 'stale-heapdump.bin is ' + size), size
assert not verify('.', 'other.bin is 4 MiB')
""",
    ),
]
