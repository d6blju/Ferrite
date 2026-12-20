"""Offline audit of Terminal-Bench development pilots. Only numeric logs and sealed receipts."""
import argparse
import json
from pathlib import Path

import p0_actions
import p0_eval as ev
import p0_public as bridge
import p0_receipt as receipt
import public_tasks


def usage(path):
    calls = []
    for line in path.read_text(encoding="utf8").splitlines():
        row = json.loads(line)
        if not isinstance(row, list) or len(row) != 3:
            raise ValueError("invalid relay row")
        ev.base.validate_usage(*row)
        calls.append(row)
    if not calls:
        raise ValueError("missing relay usage")
    return calls


def verify_attempt(folder, spec, ticket):
    def load(name):
        return bridge.load(folder / (name + ".json"))

    attempt, issued, sealed = map(load, ("attempt", "issued", "sealed"))
    verdict = load("verifier")
    reward = folder / "reward.txt"
    if (type(verdict["passed"]) is not int or type(verdict["tests"]) is not int
            or not 0 <= verdict["passed"] <= verdict["tests"] or verdict["tests"] < 1
            or verdict["reward"] != int(verdict["passed"] == verdict["tests"])
            or reward.read_text().strip() != str(verdict["reward"])):
        raise ValueError("unverified test result")
    record = receipt.grade(spec, ticket, attempt, reward, issued, sealed)
    if record != load("record"):
        raise ValueError("stored score differs")
    calls = usage(folder / "relay.jsonl")
    if (len(calls) != record["turns"]
            or list(map(sum, zip(*calls))) != [record[k] for k in p0_actions.TOKENS]):
        raise ValueError("relay totals differ")
    deadline = attempt.get("deadline", False)
    if type(deadline) is not bool or (deadline and attempt["completed"]):
        raise ValueError("inconsistent timeout")
    termination = "deadline"
    if not deadline:
        actions = p0_actions.verify(load("actions"), record)
        if calls != [[a[k] for k in p0_actions.TOKENS] for a in actions]:
            raise ValueError("per-action relay usage differs")
        termination = "completed" if attempt["completed"] else actions[-1]["outcome"]
    artifact = attempt.get("artifact_sha256")
    return record, dict(run_id=issued["run_id"], env=issued["env_id"], grader=issued["grader_id"],
                        inputs=load("inputs"), deadline=deadline, completed=attempt["completed"],
                        termination=termination, artifact_present=None if artifact is None else artifact != ev.digest(None),
                        tests=verdict["tests"], passed_tests=verdict["passed"])


def audit(root, catalogs, lock):
    spec = bridge.load(root / "plan.json")
    if spec["split"] != "dev" or spec["lock"] != lock or "offline" in spec["build"]:
        raise ValueError("only live development pilots with a matching lock")
    dev = public_tasks.load_split(catalogs / "tasks.lock", lock, "dev",
                                  swe=catalogs / "swe.jsonl", terminal=catalogs / "terminal.jsonl")
    tasks = {ev.digest([lock, t["id"]]): t for t in dev if t["dataset"] == "terminal-bench"}
    selected = [tasks[c["key"]] for c in spec["cases"]]
    rows, details, seen, fixtures = [], [], set(), {}
    for i, job in enumerate(ev.schedule(spec)):
        ticket = bridge.make_ticket(spec, selected, i)
        row, info = verify_attempt(root / f"{i:02d}", spec, ticket)
        if info["run_id"] in seen:
            raise ValueError("duplicate environment run")
        seen.add(info["run_id"])
        signature = [info[k] for k in ("env", "grader", "inputs", "tests")]
        if fixtures.setdefault(job[0], signature) != signature:
            raise ValueError("inconsistent environment or verifier")
        rows.append(row)
        details.append(dict(row, deadline=info["deadline"], completed=info["completed"],
                            termination=info["termination"], artifact_present=info["artifact_present"],
                            passed_tests=info["passed_tests"], tests=info["tests"]))
    report = ev.summarize(spec, rows)
    if (root / "results.json").exists():
        original = bridge.load(root / "results.json")
        if original["spec"] != spec or original["records"] != rows or original["report"] != report:
            raise ValueError("controller report differs")
    return {"report": report, "attempts": details}


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--root", type=Path, required=True)
    cli.add_argument("--catalogs", type=Path, required=True)
    cli.add_argument("--sha256", required=True)
    cli.add_argument("--out", required=True)
    args = cli.parse_args()
    ev.write_new(args.out, audit(args.root, args.catalogs, args.sha256))
