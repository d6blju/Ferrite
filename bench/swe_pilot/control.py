"""Oracle dev-only controller for SWE-bench Lite (`sympy__sympy-20212`)."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import time
import uuid

import p0_eval as ev
import p0_public as pb
import p0_receipt as receipt
import public_tasks

PIN = "6723b1d528aa421fa3b417509a4762ac8dcc4e25cc4a592fa1ec6e8890ca6aa0"
PRO = "deepseek-v4-pro"
TASK_ID = "swe-bench-lite/sympy__sympy-20212"
TEST_FILE = "sympy/core/tests/test_power.py"


def fingerprint(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def unit_command(check: bool, pilot_unit: Path, base_tar: Path, deps_dir: Path, runner_dir: Path, bin_dir: Path):
    options = [
        "DynamicUser=yes",
        "PrivateNetwork=yes",
        "PrivateDevices=yes",
        "ProtectHome=tmpfs",
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectProc=invisible",
        "PrivateTmp=yes",
        "TemporaryFileSystem=/run",
        "TemporaryFileSystem=/app:rw,mode=1777,size=2G",
        "MemoryMax=2G",
        "CPUQuota=100%",
        "TasksMax=96",
        "RuntimeMaxSec=1200",
        "CapabilityBoundingSet=",
        "RestrictSUIDSGID=yes",
        "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
        "WorkingDirectory=/app",
        f"BindReadOnlyPaths={pilot_unit}:/opt/pilot.py",
        f"BindReadOnlyPaths={base_tar}:/opt/base.tar.gz",
        f"BindReadOnlyPaths={deps_dir}:/usr/local/lib/python3.14/dist-packages",
    ]
    if not check:
        options += [
            "TemporaryFileSystem=/tests:ro,size=1M",
            f"BindReadOnlyPaths={runner_dir}:/opt/runner",
        ]
        for name in ("ferrited", "ferctl"):
            options.append(f"BindReadOnlyPaths={bin_dir / name}:/opt/bin/{name}")
    args = ["sudo", "-n", "systemd-run", "--wait", "--pipe", "--quiet", "--collect"]
    for option in options:
        args.extend(["-p", option])
    return args + ["/usr/bin/python3", "-I", "-B", "/opt/pilot.py", "check" if check else "agent"]


def run_check(cmd_args, instance_id, model_patch, changes, grade_spec):
    payload = {
        "instance_id": instance_id,
        "model_patch": model_patch,
        "changes": changes,
        "test_patch": grade_spec["test_patch"],
        "test_file": TEST_FILE,
        "fail_to_pass": grade_spec["FAIL_TO_PASS"],
        "pass_to_pass": grade_spec["PASS_TO_PASS"],
    }
    proc = subprocess.run(cmd_args, input=json.dumps(payload) + "\n", stdout=subprocess.PIPE, text=True, check=True)
    return json.loads(proc.stdout)


def trial(ticket, complete, key, folder: Path, paths: dict, grade_spec: dict):
    model = ticket["model"]
    budget = 600
    salt = os.urandom(32)
    start = time.monotonic()
    calls = []
    finished = None
    agent_cmd = unit_command(False, **paths)
    with subprocess.Popen(agent_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as unit:
        print(json.dumps({"ticket": ticket, "budget": budget}), file=unit.stdin, flush=True)
        for line in unit.stdout:
            msg = json.loads(line)
            if "request" not in msg:
                if finished is not None or set(msg) != {"attempt", "prediction", "changes", "commands"}:
                    raise RuntimeError("invalid completion")
                finished = msg
                continue
            body = msg["request"]
            if len(calls) >= 64 or finished or body["model"] != model or body.get("max_tokens", 4097) > 4096:
                raise RuntimeError("relay budget or protocol mismatch")
            reply = complete(body, key)
            message = reply["body"]["choices"][0]["message"]
            calls_in_reply = message.get("tool_calls") or []
            label = (
                calls_in_reply[0]["function"]["name"]
                if calls_in_reply
                else ((message.get("content") or "").strip().split() or ["none"])[0]
            )
            if label.startswith("B:"):
                label = "batch"
            if label not in (
                "read", "write", "write_file", "exec", "batch", "run_shell", "check", "find",
                "outline", "read_file", "edit_file", "patch", "done", "repo_map", "search",
                "mem_read", "probe", "explore",
            ):
                label = "other"
            flags = {"n": len(calls_in_reply), "limited": reply["body"]["choices"][0].get("finish_reason") == "length"}
            if label == "exec":
                try:
                    cmd = json.loads(calls_in_reply[0]["function"]["arguments"])["cmd"]
                    flags.update(
                        multi=len(cmd.splitlines()) > 1,
                        wait=cmd.strip() == "wait",
                        fingerprint=hashlib.sha256(salt + cmd.encode()).hexdigest(),
                    )
                except (TypeError, ValueError, KeyError, AttributeError):
                    flags.update(invalid=True)
            with (folder / "activity.jsonl").open("a", encoding="utf-8") as log:
                print(json.dumps([round(time.monotonic() - start, 3), label, flags]), file=log)
            if reply["body"]["model"] != (model if key else "offline"):
                raise RuntimeError("wrong upstream model")
            usage = reply["body"]["usage"]
            calls.append([usage[k] for k in ("prompt_tokens", "prompt_cache_hit_tokens", "completion_tokens")])
            with (folder / "relay.jsonl").open("a", encoding="utf-8") as log:
                print(json.dumps(calls[-1]), file=log)
            print(json.dumps(reply), file=unit.stdin, flush=True)
        if unit.wait() or not finished:
            raise RuntimeError("worker did not finish")

    ev.write_new(folder / "commands.json", finished["commands"])
    attempt = finished["attempt"]
    prediction = finished["prediction"]
    if attempt is None:
        if not calls:
            raise RuntimeError("no usage at deadline")
        measured = dict(zip(("prompt_tokens", "cached_tokens", "output_tokens"), map(sum, zip(*calls))))
        measured.update(turns=len(calls), elapsed_s=budget)
        attempt = {
            "plan": ticket["plan"],
            "job": ticket["job"],
            "completed": False,
            "deadline": True,
            "usage": measured,
            "prediction": prediction,
        }
    elif calls != [[t[k] for k in ("prompt_tokens", "cached_tokens", "output_tokens")] for t in attempt["usage"]["actions"]]:
        raise RuntimeError("relay or event mismatch")
    if "actions" in attempt["usage"]:
        ev.write_new(folder / "actions.json", attempt["usage"].pop("actions"))
    attempt["patch_sha256"] = ev.digest(prediction["model_patch"])
    ev.write_new(folder / "attempt.json", attempt)

    check_cmd = unit_command(True, **paths)
    verdict = run_check(check_cmd, ticket["task_id"], prediction["model_patch"], finished["changes"], grade_spec)
    ev.write_new(folder / "verifier.json", verdict)
    with (folder / "reward.txt").open("x", encoding="utf-8") as f:
        print(verdict["reward"], file=f)
    return attempt, verdict


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--live", action="store_true")
    cli.add_argument("--calibrate-check", action="store_true")
    cli.add_argument("--catalog", type=Path, required=True)
    cli.add_argument("--swe-dev", type=Path, required=True)
    cli.add_argument("--runner-dir", type=Path, required=True)
    cli.add_argument("--bin-dir", type=Path, required=True)
    cli.add_argument("--relay-script", type=Path, required=True)
    cli.add_argument("--pilot-unit", type=Path, required=True)
    cli.add_argument("--out", type=Path, required=True)
    args = cli.parse_args()
    os.umask(0o077)

    swe_dev = args.swe_dev.resolve(strict=True)
    base_tar = (swe_dev / "base.tar.gz").resolve(strict=True)
    mpmath_zip = (swe_dev / "mpmath.zip").resolve(strict=True)
    deps_dir = (swe_dev / "deps").resolve(strict=True)
    grade_path = (swe_dev / "grade.json").resolve(strict=True)
    grade_spec = json.loads(grade_path.read_bytes())

    paths = {
        "pilot_unit": args.pilot_unit.resolve(strict=True),
        "base_tar": base_tar,
        "deps_dir": deps_dir,
        "runner_dir": args.runner_dir.resolve(strict=True),
        "bin_dir": args.bin_dir.resolve(strict=True),
    }

    if args.calibrate_check:
        import tarfile
        check_cmd = unit_command(True, **paths)
        empty_v = run_check(check_cmd, "sympy__sympy-20212", "", {}, grade_spec)
        with tarfile.open(base_tar, "r:gz") as tf:
            member = next(m for m in tf.getmembers() if m.name.endswith("/sympy/core/power.py"))
            orig = tf.extractfile(member).read()
        noop_bytes = orig + b"\n# offline calibration comment\n"
        noop_patch = "diff --git a/sympy/core/power.py b/sympy/core/power.py\n--- a/sympy/core/power.py\n+++ b/sympy/core/power.py\n@@ -1 +1 @@\n+# offline calibration comment\n"
        noop_v = run_check(
            check_cmd,
            "sympy__sympy-20212",
            noop_patch,
            {"sympy/core/power.py": base64.b64encode(noop_bytes).decode("ascii")},
            grade_spec,
        )
        print(json.dumps({"empty": empty_v, "noop": noop_v}, indent=2))
        if empty_v["reward"] != 0 or empty_v["empty_patch_ids"] != ["sympy__sympy-20212"]:
            raise RuntimeError("empty patch calibration failed")
        if (noop_v["reward"] != 0 or noop_v["fail_to_pass_passed"] != 0
                or noop_v["pass_to_pass_passed"] != len(grade_spec["PASS_TO_PASS"])):
            raise RuntimeError("noop patch calibration failed")
        return

    catalog = args.catalog.resolve(strict=True)
    tasks = public_tasks.load_split(
        catalog / "tasks.lock", PIN, "dev", swe=catalog / "swe.jsonl", terminal=catalog / "terminal.jsonl"
    )
    task, = [t for t in tasks if t["id"] == TASK_ID]
    build = "p0-20261220-pro-swe-sympy-20212-600s" + ("" if args.live else "-offline")
    spec = ev.plan([task], split="dev", lock=PIN, model=PRO, arms="BC", rates=[0.66, 0.022, 1.98], build=build)
    args.out.mkdir()
    ev.write_new(args.out / "plan.json", spec)

    bridge = runpy.run_path(str(args.relay_script.resolve(strict=True)))
    if bridge["MODEL"] != spec["model"]:
        raise RuntimeError("use an isolated relay pinned to the selected model")
    key = bridge["KEYFILE"].read_text().strip() if args.live else None
    if args.live and not key:
        raise RuntimeError("missing key")

    original = socket.getaddrinfo

    def resolve(host, port, family=0, *a, **kw):
        if host == "api.deepseek.com" and not family:
            family = socket.AF_INET
        return original(host, port, family, *a, **kw)

    socket.getaddrinfo = resolve
    env_id = f"ubuntu-arm64-systemd-swe-v1:{fingerprint(base_tar)[:16]}:{fingerprint(mpmath_zip)[:16]}"
    grader_id = fingerprint(grade_path)
    from concurrent.futures import ThreadPoolExecutor

    def run_job(pair):
        index, job = pair
        ticket = pb.make_ticket(spec, [task], index)
        folder = args.out / f"{index:02d}"
        folder.mkdir()
        issued = receipt.issue(spec, ticket, env_id, grader_id, uuid.uuid4().hex)
        ev.write_new(folder / "issued.json", issued)
        attempt, verdict = trial(ticket, bridge["complete"], key, folder, paths, grade_spec)
        verifier_file = folder / "verifier.json"
        sealed = receipt.seal(issued, ticket, attempt, verifier_file)
        ev.write_new(folder / "sealed.json", sealed)
        record = receipt.grade(spec, ticket, attempt, verifier_file, issued, sealed)
        ev.write_new(folder / "record.json", record)
        print(
            index,
            job[2],
            job[1],
            record["turns"],
            attempt["completed"],
            verdict.get("fail_to_pass_passed", 0),
            verdict.get("pass_to_pass_passed", 0),
            verdict["reward"],
            record["passed"],
            flush=True,
        )
        if not args.live and (record["passed"] or verdict["reward"]):
            raise RuntimeError("empty submission passed")
        return record

    if not args.live:
        jobs = list(enumerate(ev.schedule(spec)))
        run_job(jobs[0])
        run_job(jobs[1])
        return

    with ThreadPoolExecutor(max_workers=3) as pool:
        rows = list(pool.map(run_job, enumerate(ev.schedule(spec))))
    ev.write_new(args.out / "results.json", {"spec": spec, "records": rows, "report": ev.summarize(spec, rows)})


if __name__ == "__main__":
    main()
