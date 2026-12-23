"""P0 multi-arm driver and scorer. Use live runs only inside a disposable Linux worker."""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
from statistics import median

import real_llm_bench as base
import p0_actions
from strong_baseline import run_strong_baseline_scenario

ARMS = {"A": "whole-file", "B": "strong", "C": "native", "D": "dsl", "C1": "native-sync", "C2": "native-async",
        "C3": "native-guards"}
# Opt-in daemon switches per arm. C3 = C plus the repeat warning and the pre-done checklist.
ARM_ARGS = {"C3": ("--repeat-warn", "--done-checklist")}
FIELDS = ("turns", "prompt_tokens", "cached_tokens", "output_tokens", "elapsed_s", "passed")


def digest(data):
    return hashlib.sha256(json.dumps(data, sort_keys=True, separators=(",", ":"),
                                     allow_nan=False).encode()).hexdigest()


def write_new(path, data):
    text = json.dumps(data, ensure_ascii=False, indent=2, allow_nan=False) + "\n"
    with Path(path).open("x", encoding="utf-8", newline="\n") as stream:
        stream.write(text)


def plan(tasks, *, rates, arms="BC", repeats=3, model="deepseek-flash",
         split="smoke", lock=None, build="local", output_limit=None):
    """Redact IDs/prompts in public schedules. Bind every measurement to this plan."""
    if output_limit is None:
        output_limit = base.MAX_OUTPUT_TOKENS
    if type(output_limit) is not int or not 1 <= output_limit <= 65536:
        raise ValueError("invalid output token limit")
    if not tasks or len({t["id"] for t in tasks}) != len(tasks):
        raise ValueError("empty or duplicate task list")
    if isinstance(arms, str) and ("," in arms or arms in ("C1", "C2", "C3")):
        arms = arms.split(",")
    if not arms or len(set(arms)) != len(arms) or set(arms) - ARMS.keys():
        raise ValueError("expected distinct arms A/B/C/D or comma-separated B,C1,C2")
    if type(repeats) is not int or repeats < 3:
        raise ValueError("at least three repeats per task")
    if len(rates) != 3 or any(type(v) not in (int, float) or not math.isfinite(v) or v < 0 for v in rates):
        raise ValueError("expected three nonnegative USD rates per million tokens")
    if not rates[0] or not rates[2]:
        raise ValueError("uncached input and output prices required")
    if split not in ("smoke", "dev", "validation", "test") or (split != "smoke" and not lock):
        raise ValueError("public tasks require a verified lock")
    cases = [{"key": digest([lock, t["id"]]) if lock else t["id"], "suite": t["suite"]}
             for t in tasks]
    return dict(version=1, cases=cases, split=split, lock=lock, build=build, arms=arms,
                repeats=repeats, usd_per_million=list(rates), model=model, provider="deepseek",
                thinking="disabled", repeat_limit=3, turn_limit=base.MAX_TURNS,
                output_limit=output_limit)


def schedule(spec):
    """Rotate first position across tasks and repeats, keeping arms adjacent."""
    arms = spec["arms"]
    for n in range(spec["repeats"]):
        for i, case in enumerate(spec["cases"]):
            offset = (i + n) % len(arms)
            for arm in arms[offset:] + arms[:offset]:
                yield case["key"], n + 1, arm


def trial(task, arm, model, url, key, bin_dir, *, actions=False):
    if arm in ("A", "B"):
        runner = base.run_baseline_scenario if arm == "A" else run_strong_baseline_scenario
        data = runner(task, url, key, model, 0.1, repeat_limit=3, disable_thinking=True, trace=actions)
    else:
        mode = {"C": "native", "C1": "native", "C2": "native", "C3": "native", "D": "dsl"}[arm]
        data = base.run_ferrite_scenario(task, "deepseek", url, key, model, 0.1, bin_dir,
                                         repeat_limit=3, tool_mode=mode, sync_exec=arm == "C1",
                                         background_after_secs=2 if arm == "C2" else None,
                                         trace="actions" if actions else False,
                                         extra_args=ARM_ARGS.get(arm, ()))
    measured = {k: data[k] for k in FIELDS}
    if actions:
        turns = p0_actions.baseline(data["turn_trace"]) if arm in ("A", "B") else data["actions"]
        measured["actions"] = p0_actions.verify(turns, measured)
    return measured


def record(spec, job, measured):
    base.validate_usage(*(measured[k] for k in ("prompt_tokens", "cached_tokens", "output_tokens")))
    seconds = measured["elapsed_s"]
    if (type(measured["passed"]) is not bool or type(measured["turns"]) is not int
            or not 1 <= measured["turns"] <= spec["turn_limit"]
            or type(seconds) not in (float, int) or not math.isfinite(seconds) or seconds < 0):
        raise ValueError("invalid trial measurement")
    result = dict(plan=digest(spec), case=job[0], repeat=job[1], arm=job[2],
                  **{k: measured[k] for k in FIELDS})
    if "actions" in measured and spec["split"] in ("smoke", "dev"):
        result["actions"] = p0_actions.verify(measured["actions"], measured)
    return result


def spread(nums):
    return {"median": median(nums), "min": min(nums), "max": max(nums)}


def aggregate(rows, rates):
    miss, hit, output = rates
    def charge(r):
        return ((r["prompt_tokens"] - r["cached_tokens"]) * miss + r["cached_tokens"] * hit
                + r["output_tokens"] * output) / 1_000_000
    costs = [charge(r) for r in rows]
    spent = math.fsum(costs)
    success = sum(r["passed"] for r in rows)
    latency = sorted(r["elapsed_s"] for r in rows)
    return dict(attempts=len(rows), solved=success, pass_rate=success / len(rows),
                total_usd=spent, usd_per_solve=spent / success if success else None,
                trial_usd=spread(costs), turns=spread([r["turns"] for r in rows]),
                total_turns=sum(r["turns"] for r in rows), elapsed_s=spread(latency),
                p95_s=latency[math.ceil(0.95 * len(latency)) - 1],
                **{k: sum(r[k] for r in rows) for k in ("prompt_tokens", "cached_tokens", "output_tokens")})


def summarize(spec, records):
    """Require the exact Cartesian product. Infrastructure gaps are never zero-cost failures."""
    expected = set(schedule(spec))
    by_job = {}
    for row in records:
        job = row["case"], row["repeat"], row["arm"]
        if (type(row["repeat"]) is not int or job not in expected or job in by_job
                or row != record(spec, job, row)):
            raise ValueError("unexpected, duplicate or incompatible result")
        by_job[job] = row
    if len(by_job) != len(expected):
        raise ValueError(f"incomplete matrix: {len(expected)-len(by_job)} missing")
    if len({"actions" in r for r in by_job.values()}) != 1:
        raise ValueError("incomplete action telemetry")
    rates, arms = spec["usd_per_million"], spec["arms"]

    def group(keys):
        rows = [r for r in by_job.values() if r["case"] in keys]
        scores = {arm: aggregate([r for r in rows if r["arm"] == arm], rates) for arm in arms}
        if "actions" in rows[0]:
            for arm in arms:
                scores[arm]["actions"] = p0_actions.summarize([r for r in rows if r["arm"] == arm], rates)
        pairs = Counter((r["case"], r["repeat"]) for r in rows if r["passed"])
        common = [r for r in rows if pairs[r["case"], r["repeat"]] == len(arms)]
        paired = {a: aggregate([r for r in common if r["arm"] == a], rates) for a in arms} if common else {}
        return {"tasks": len(keys), "all": scores, "common_success": paired}

    cases = spec["cases"]
    report = {"plan": digest(spec), "split": spec["split"], "usd_per_million": rates,
              "overall": group({c["key"] for c in cases}),
              "suites": {s: group({c["key"] for c in cases if c["suite"] == s})
                         for s in sorted({c["suite"] for c in cases})}}
    if spec["split"] in ("dev", "smoke"):
        report["per_case"] = {c["key"]: group({c["key"]}) for c in cases}
    return report


def run_smoke(spec, tasks, url, key, bin_dir):
    if spec["split"] != "smoke":
        raise ValueError("use an external grader for public tasks")
    lookup = {t["id"]: t for t in tasks}
    rows = []
    for job in schedule(spec):
        result = trial(lookup[job[0]], job[2], spec["model"], url, key, bin_dir, actions=True)
        rows.append(record(spec, job, result))
    return {"spec": spec, "records": rows, "report": summarize(spec, rows)}


def common_args(p):
    p.add_argument("--arms", default="BC", help="BC daily, B,C1,C2 scheduling ablation, D legacy replay")
    p.add_argument("--model", default="deepseek-flash")
    p.add_argument("--rates", type=float, nargs=3, required=True, metavar=("MISS", "HIT", "OUT"))
    p.add_argument("--repeats", type=int, default=3)
    p.add_argument("--build", required=True, help="immutable experiment/build identifier")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cmd = cli.add_subparsers(dest="mode", required=True)
    live = cmd.add_parser("smoke", help="real API, built-in development fixtures only")
    common_args(live)
    live.add_argument("--base-url", default=base.PROVIDERS["deepseek"][1])
    live.add_argument("--bin-dir", type=os.path.abspath, default=base.DEFAULT_BIN_DIR)
    live.add_argument("--scenario", action="append", required=True)
    live.add_argument("--report", required=True)
    score = cmd.add_parser("score")
    score.add_argument("--plan", required=True)
    score.add_argument("--records", nargs="+", required=True)
    score.add_argument("--report", required=True)
    args = cli.parse_args()
    if Path(args.report).exists():
        cli.error("refusing to overwrite report")
    if args.mode == "score":
        spec = json.loads(Path(args.plan).read_bytes())
        records = [json.loads(Path(p).read_bytes()) for p in args.records]
        result = summarize(spec, records)
    else:
        cases = {t["id"]: t for t in base.SCENARIOS}
        if set(args.scenario) - cases.keys():
            cli.error("unknown built-in scenario")
        tasks = [cases[name] for name in args.scenario]
        spec = plan(tasks, rates=args.rates, arms=args.arms, repeats=args.repeats,
                    model=args.model, build=args.build)
        if set(spec["arms"]) - {"A", "B"}:
            base.check_binaries(args.bin_dir)
        key = os.environ.pop("DEEPSEEK_API_KEY", "")
        if not key:
            cli.error("missing DeepSeek key or isolated worker relay")
        result = run_smoke(spec, tasks, args.base_url, key, args.bin_dir)
    write_new(args.report, result)


if __name__ == "__main__":
    main()
