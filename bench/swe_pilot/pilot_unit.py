"""In-unit entry points for the isolated SWE-bench dev pilot (`sympy__sympy-20212`)."""
import base64
import copy
import difflib
import http.server
import json
import os
from pathlib import Path
import re
import signal
import sys
import tarfile
import threading

SKIP_PARTS = {"__pycache__", ".pytest_cache", ".git"}
HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def safe_rel(ws: Path, rel: str) -> Path:
    p = Path(rel)
    if p.is_absolute() or ".." in p.parts or not rel:
        raise ValueError(f"unsafe relative path: {rel}")
    target = ws / p
    # Reject symlinks along parent directories or target
    cur = ws
    for part in p.parts:
        cur = cur / part
        if cur.is_symlink():
            raise ValueError(f"symlink not allowed: {rel}")
    return target


def unpack_base(tar_path: Path, dest: Path, only_paths=None):
    want = set(only_paths) if only_paths is not None else None
    with tarfile.open(tar_path, "r:gz") as tf:
        for m in tf.getmembers():
            parts = m.name.split("/", 1)
            if len(parts) != 2 or not parts[1]:
                continue
            rel = parts[1]
            if want is not None and rel not in want:
                continue
            m_copy = copy.copy(m)
            m_copy.name = rel
            tf.extract(m_copy, dest, filter="tar")


def read_base_files(tar_path: Path) -> dict[str, bytes]:
    files = {}
    with tarfile.open(tar_path, "r:gz") as tf:
        for m in tf.getmembers():
            if not m.isfile():
                continue
            parts = m.name.split("/", 1)
            if len(parts) != 2 or not parts[1]:
                continue
            f = tf.extractfile(m)
            if f is not None:
                files[parts[1]] = f.read()
    return files


def scan_workspace(ws: Path) -> dict[str, bytes]:
    files = {}
    for root, dirs, names in os.walk(ws, followlinks=False):
        dirs[:] = sorted(d for d in dirs if d not in SKIP_PARTS and not (Path(root) / d).is_symlink())
        for name in sorted(names):
            if name.endswith((".pyc", ".pyo")):
                continue
            p = Path(root) / name
            if p.is_symlink() or not p.is_file():
                continue
            rel = p.relative_to(ws).as_posix()
            files[rel] = p.read_bytes()
    return files


def collect_changes(tar_path: Path, ws: Path):
    base = read_base_files(tar_path)
    curr = scan_workspace(ws)
    changes = {}
    diffs = []
    for rel in sorted(base.keys() | curr.keys()):
        old = base.get(rel)
        new = curr.get(rel)
        if old == new:
            continue
        changes[rel] = None if new is None else base64.b64encode(new).decode("ascii")
        old_lines = [] if old is None else old.decode("utf-8", "replace").splitlines(keepends=True)
        new_lines = [] if new is None else new.decode("utf-8", "replace").splitlines(keepends=True)
        diff = list(difflib.unified_diff(
            old_lines, new_lines,
            fromfile="/dev/null" if old is None else f"a/{rel}",
            tofile="/dev/null" if new is None else f"b/{rel}",
        ))
        if diff:
            diffs.append(f"diff --git a/{rel} b/{rel}\n" + "".join(diff))
    return changes, "".join(diffs)


def apply_unified_patch(ws: Path, patch_text: str) -> list[str]:
    lines = patch_text.splitlines(keepends=True)
    i = 0
    touched = []
    while i < len(lines):
        if not lines[i].startswith("diff --git "):
            i += 1
            continue
        i += 1
        old_path = new_path = None
        while i < len(lines) and not lines[i].startswith("@@ ") and not lines[i].startswith("diff --git "):
            if lines[i].startswith("--- "):
                old_path = lines[i][4:].strip()
            elif lines[i].startswith("+++ "):
                new_path = lines[i][4:].strip()
            i += 1
        if not new_path or not new_path.startswith("b/"):
            raise ValueError(f"unsupported patch target: {old_path} -> {new_path}")
        rel = new_path[2:]
        target = safe_rel(ws, rel)
        src = target.read_text(encoding="utf-8").splitlines(keepends=True)
        out = []
        pos = 0
        while i < len(lines) and lines[i].startswith("@@ "):
            m = HUNK_RE.match(lines[i])
            if not m:
                raise ValueError(f"bad hunk header: {lines[i]}")
            old_start = int(m.group(1))
            i += 1
            idx = max(0, old_start - 1)
            if idx < pos:
                raise ValueError("overlapping hunk")
            out.extend(src[pos:idx])
            while i < len(lines) and not lines[i].startswith(("@@ ", "diff --git ")):
                line = lines[i]
                if line.startswith("\\ No newline"):
                    i += 1
                    continue
                tag, body = line[0], line[1:]
                if tag == " ":
                    if idx >= len(src) or src[idx] != body:
                        raise ValueError(f"context mismatch in {rel} at line {idx + 1}")
                    out.append(src[idx])
                    idx += 1
                elif tag == "-":
                    if idx >= len(src) or src[idx] != body:
                        raise ValueError(f"delete mismatch in {rel} at line {idx + 1}")
                    idx += 1
                elif tag == "+":
                    out.append(body)
                else:
                    raise ValueError(f"unexpected diff prefix: {line!r}")
                i += 1
            pos = idx
        out.extend(src[pos:])
        target.write_text("".join(out), encoding="utf-8")
        touched.append(rel)
    return touched


def test_patch_targets(patch_text: str) -> list[str]:
    targets = []
    for line in patch_text.splitlines():
        if line.startswith("+++ b/"):
            targets.append(line[6:].strip())
    return targets


def agent(payload):
    import p0_eval as ev
    import p0_public as pb
    from worker import Forward  # Oracle's private stdio inference bridge

    base_tar = Path("/opt/base.tar.gz")
    ws = Path("/app")
    unpack_base(base_tar, ws)
    ticket = payload["ticket"]
    budget = payload["budget"]
    if budget != 600:
        raise ValueError("invalid pilot budget")

    with http.server.HTTPServer(("127.0.0.1", 0), Forward) as bridge:
        threading.Thread(target=bridge.serve_forever, daemon=True).start()

        class AgentDeadline(BaseException):
            pass

        def stop(*_):
            raise AgentDeadline()

        signal.signal(signal.SIGALRM, stop)
        commands = []
        task = {
            "goal": ticket["goal"],
            "workspace": str(ws),
            "setup": lambda _ws: None,
            "verify": lambda _ws, _summary: True,
            "command_audit": commands,
        }
        signal.alarm(budget)
        try:
            measured = ev.trial(
                task,
                ticket["job"][2],
                ticket["model"],
                f"http://127.0.0.1:{bridge.server_port}/v1",
                "isolated-stdio-bridge",
                "/opt/bin",
                actions=True,
            )
            attempt = {
                "plan": ticket["plan"],
                "job": ticket["job"],
                "completed": measured.pop("passed"),
                "usage": measured,
            }
        except AgentDeadline:
            attempt = None
        finally:
            signal.alarm(0)
            bridge.shutdown()

    changes, model_patch = collect_changes(base_tar, ws)
    prediction = {
        "instance_id": ticket["task_id"],
        "model_name_or_path": pb.prediction_name(ticket),
        "model_patch": model_patch,
    }
    if attempt is not None:
        attempt["prediction"] = prediction
    print(json.dumps({
        "attempt": attempt,
        "prediction": prediction,
        "changes": changes,
        "commands": commands,
    }), flush=True)


def check(payload):
    import pytest

    base_tar = Path("/opt/base.tar.gz")
    ws = Path("/app")
    instance_id = payload["instance_id"]
    model_patch = payload["model_patch"]
    if not model_patch.strip():
        print(json.dumps({
            "resolved_ids": [],
            "unresolved_ids": [],
            "empty_patch_ids": [instance_id],
            "error_ids": [],
            "tests": 0,
            "passed": 0,
            "fail_to_pass_passed": 0,
            "fail_to_pass_total": len(payload["fail_to_pass"]),
            "pass_to_pass_passed": 0,
            "pass_to_pass_total": len(payload["pass_to_pass"]),
            "fail_to_pass_ok": False,
            "pass_to_pass_ok": False,
            "reward": 0,
        }))
        return

    unpack_base(base_tar, ws)
    for rel, b64 in payload["changes"].items():
        target = safe_rel(ws, rel)
        if b64 is None:
            if target.exists():
                target.unlink()
        else:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(base64.b64decode(b64, validate=True))

    # Reset test_patch target files back to base commit before applying official test_patch.
    reset_targets = test_patch_targets(payload["test_patch"])
    for rel in reset_targets:
        safe_rel(ws, rel)
    unpack_base(base_tar, ws, only_paths=reset_targets)
    apply_unified_patch(ws, payload["test_patch"])

    outcomes = {}
    broken = []

    class Recorder:
        def pytest_runtest_logreport(self, report):
            name = report.nodeid.split("::")[-1]
            if report.when == "call":
                outcomes[name] = report.outcome
            elif report.failed:
                broken.append(f"{name}:{report.when}:{report.outcome}")

    with open(os.devnull, "w") as null:
        saved = os.dup(1)
        os.dup2(null.fileno(), 1)
        try:
            rc = pytest.main(
                ["-q", "-p", "no:cacheprovider", payload["test_file"]],
                plugins=[Recorder()],
            )
            sys.stdout.flush()
        finally:
            os.dup2(saved, 1)
            os.close(saved)

    f2p = payload["fail_to_pass"]
    p2p = payload["pass_to_pass"]
    f2p_ok = all(outcomes.get(name) == "passed" for name in f2p)
    p2p_ok = all(outcomes.get(name) == "passed" for name in p2p)
    missing = [name for name in (f2p + p2p) if name not in outcomes]
    if rc not in (0, 1) or missing:
        raise RuntimeError(f"incomplete verifier run: rc={rc}, missing={missing}, broken={broken}")
    resolved = bool(rc == 0 and f2p_ok and p2p_ok and not broken)
    print(json.dumps({
        "resolved_ids": [instance_id] if resolved else [],
        "unresolved_ids": [] if resolved else [instance_id],
        "empty_patch_ids": [],
        "error_ids": [],
        "tests": len(outcomes),
        "passed": sum(1 for v in outcomes.values() if v == "passed"),
        "fail_to_pass_passed": sum(1 for n in f2p if outcomes.get(n) == "passed"),
        "fail_to_pass_total": len(f2p),
        "pass_to_pass_passed": sum(1 for n in p2p if outcomes.get(n) == "passed"),
        "pass_to_pass_total": len(p2p),
        "fail_to_pass_ok": f2p_ok,
        "pass_to_pass_ok": p2p_ok,
        "broken": broken,
        "reward": int(resolved),
    }))


if __name__ == "__main__":
    if os.getuid() == 0 or set(os.listdir("/sys/class/net")) != {"lo"} or Path.cwd() != Path("/app"):
        raise RuntimeError("expected an isolated unit")
    data = json.loads(sys.stdin.readline())
    if sys.argv[1] == "check":
        check(data)
    elif sys.argv[1] == "agent":
        if Path("/tests").exists() and list(Path("/tests").iterdir()):
            raise RuntimeError("tests exposed to agent")
        sys.path.insert(0, "/opt/runner")
        agent(data)
    else:
        raise ValueError(f"unknown stage: {sys.argv[1]}")
