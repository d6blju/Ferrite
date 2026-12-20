"""Public evaluation bridge. Keep catalogs, planning and grading OUTSIDE the task image.

The caller provides a fresh prepared repository or Terminal-Bench environment per
job, a restricted inference relay and an independent official evaluator.
Only a ticket crosses into the worker. A completed attempt is not yet a pass.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess

import p0_eval as ev
import public_tasks


def load(path):
    return json.loads(Path(path).read_bytes())


def sources(args):
    return public_tasks.load_split(args.lock, args.sha256, args.split,
                                   swe=args.swe, terminal=args.terminal)


def make_ticket(spec, tasks, index):
    jobs = list(ev.schedule(spec))
    if not 0 <= index < len(jobs):
        raise ValueError("job index out of range")
    expected = ev.plan(tasks, rates=spec["usd_per_million"], arms=spec["arms"],
                       repeats=spec["repeats"], model=spec["model"], split=spec["split"],
                       lock=spec["lock"], build=spec["build"],
                       output_limit=spec.get("output_limit"))
    if spec != expected:
        raise ValueError("schedule or task mismatch")
    case, rep, arm = jobs[index]
    task = next(t for t in tasks if ev.digest([spec["lock"], t["id"]]) == case)
    return {"plan": ev.digest(spec), "job": [case, rep, arm], "model": spec["model"], "split": spec["split"],
            "goal": task["goal"], "dataset": task["dataset"], "task_id": task["task_id"],
            "revision": task["revision"], **{k: task[k] for k in ("base_commit", "repo", "path") if k in task}}


def git(root, *args):
    return subprocess.check_output(["git", "-C", str(root), "-c", "core.hooksPath=/dev/null",
                                    "-c", "core.fsmonitor=false", *args], stderr=subprocess.DEVNULL)


def run_worker(ticket, workspace, relay, bin_dir, *, command_audit=None):
    """In-image only. The relay holds credentials; don't inherit user secrets."""
    root = Path(workspace).resolve(strict=True)
    if not root.is_dir() or root.parent == root:
        raise ValueError("expected a task workspace")
    swe = ticket["dataset"].startswith("swe-bench-")
    if swe:
        if (git(root, "rev-parse", "HEAD").decode().strip() != ticket["base_commit"]
                or git(root, "status", "--porcelain") or git(root, "rev-parse", "--show-prefix").strip()):
            raise ValueError("expected clean repository at frozen base commit")
    # No hidden tests in the worker. The grader will independently score the output.
    task = {"goal": ticket["goal"], "workspace": str(root),
            "setup": lambda ws: None, "verify": lambda ws, summary: True}
    if command_audit is not None:
        if ticket.get("split") != "dev":
            raise ValueError("command diagnostics require a development task")
        task["command_audit"] = command_audit
    measured = ev.trial(task, ticket["job"][2], ticket["model"], relay, "isolated-stdio-bridge", bin_dir,
                        actions=ticket.get("split") == "dev")
    attempt = {"plan": ticket["plan"], "job": ticket["job"],
               "completed": measured.pop("passed"), "usage": measured}
    if swe:
        # Run git only in the disposable image, never on the grader host.
        git(root, "add", "-A", "--", ".")
        patch = git(root, "diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv",
                    ticket["base_commit"], "--", ".").decode("utf-8")
        attempt["prediction"] = {"instance_id": ticket["task_id"],
                                 "model_name_or_path": prediction_name(ticket), "model_patch": patch}
    return attempt


def prediction_name(ticket):
    _, rep, arm = ticket["job"]
    return f"ferrite-{ticket['plan'][:16]}-{arm}-{rep}"


def prediction(ticket, attempt):
    if ticket["job"] != attempt["job"] or ticket["plan"] != attempt["plan"]:
        raise ValueError("wrong trial")
    row = attempt["prediction"]
    if (row["instance_id"] != ticket["task_id"] or row["model_name_or_path"] != prediction_name(ticket)
            or not isinstance(row["model_patch"], str)):
        raise ValueError("incorrect SWE prediction")
    return {k: row[k] for k in ("instance_id", "model_name_or_path", "model_patch")}


def grade(spec, ticket, attempt, result_file):
    job = ticket["job"]
    if (ev.digest(spec) != ticket["plan"] or attempt["plan"] != ticket["plan"]
            or job != attempt["job"] or tuple(job) not in ev.schedule(spec)
            or ev.digest([spec["lock"], ticket["dataset"] + "/" + ticket["task_id"]]) != job[0]
            or type(attempt["completed"]) is not bool):
        raise ValueError("mismatched attempt")
    if ticket["dataset"].startswith("swe-bench-"):
        row = prediction(ticket, attempt)
        report = load(result_file)
        states = []
        for key in ("resolved_ids", "unresolved_ids", "empty_patch_ids", "error_ids"):
            ids = report.get(key, [])
            if not isinstance(ids, list):
                raise ValueError("invalid evaluator result")
            states.extend(key for item in ids if item == row["instance_id"])
        if len(states) != 1 or states[0] == "error_ids":
            raise ValueError("missing, conflicting or failed SWE grade")
        passed = states[0] == "resolved_ids"
        if passed and not row["model_patch"].strip():
            raise ValueError("resolved grade without patch")
    elif ticket["dataset"] == "terminal-bench":
        # Accept binary verifier rewards only, never the agent's exit code.
        value = Path(result_file).read_text(encoding="utf8").strip()
        if value not in ("0", "0.0", "1", "1.0"):
            raise ValueError("invalid binary verifier reward")
        passed = float(value) == 1
    else:
        raise ValueError("unknown public evaluator")
    return ev.record(spec, job, {**attempt["usage"], "passed": passed and attempt["completed"]})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="stage", required=True)
    plan = subs.add_parser("plan")
    ev.common_args(plan)
    ticket = subs.add_parser("ticket")
    worker = subs.add_parser("worker")
    export = subs.add_parser("prediction")
    grade_cmd = subs.add_parser("grade")
    for p in (plan, ticket, worker, export, grade_cmd):
        p.add_argument("--out", required=True)
    for p in (plan, ticket):
        p.add_argument("--lock", required=True)
        p.add_argument("--sha256", required=True)
        p.add_argument("--split", choices=public_tasks.SPLITS, required=True)
        p.add_argument("--swe")
        p.add_argument("--terminal")
    for p in (ticket, grade_cmd):
        p.add_argument("--plan", required=True)
    ticket.add_argument("--index", type=int, required=True)
    for p in (worker, export, grade_cmd):
        p.add_argument("--ticket", required=True)
    for p in (export, grade_cmd):
        p.add_argument("--attempt", required=True)
    worker.add_argument("--workspace", required=True)
    worker.add_argument("--relay", required=True)
    worker.add_argument("--bin-dir", type=os.path.abspath, required=True)
    grade_cmd.add_argument("--result", required=True)
    args = parser.parse_args()
    if Path(args.out).exists():
        parser.error("output already exists")
    if args.stage == "plan":
        data = ev.plan(sources(args), rates=args.rates, arms=args.arms, repeats=args.repeats,
                       model=args.model, build=args.build, split=args.split, lock=args.sha256)
        print(json.dumps({"plan": ev.digest(data), "jobs": len(list(ev.schedule(data)))}))
    elif args.stage == "ticket":
        spec = load(args.plan)
        if args.split != spec["split"] or args.sha256 != spec["lock"]:
            parser.error("wrong split or catalog")
        data = make_ticket(spec, sources(args), args.index)
    elif args.stage == "worker":
        data = run_worker(load(args.ticket), args.workspace, args.relay, args.bin_dir)
    elif args.stage == "prediction":
        data = prediction(load(args.ticket), load(args.attempt))
        with Path(args.out).open("x", encoding="utf8") as stream:
            stream.write(json.dumps(data) + "\n")
        return
    else:
        data = grade(load(args.plan), load(args.ticket), load(args.attempt), args.result)
    ev.write_new(args.out, data)


if __name__ == "__main__":
    main()
