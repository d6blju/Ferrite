"""Live M1 runner: ops holdout (20 tasks) and the code holdout, any arm mix, resumable.

    python3 bench/run_ops_holdout.py --arms B,C,C3 --repeats 5 --rates 0.15 0.003 0.60 \
        --build m1-20261223 --bin-dir target/debug --report reports/m1.json --api-key-file ~/.deepseek-key

Spends real model credits. Use a disposable Linux worker. The key never leaves this process
and the daemon, and is not written to the report. The report is rewritten after every trial,
so a crash keeps finished attempts. Re-run with --resume to skip them.
"""

import argparse
import json
import os
import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import p0_eval  # noqa: E402
import real_llm_bench as base  # noqa: E402
from ops_holdout import OPS_HOLDOUT  # noqa: E402
from real_llm_holdout import HOLDOUT  # noqa: E402

SUITES = {"ops": OPS_HOLDOUT, "code": HOLDOUT, "all": OPS_HOLDOUT + HOLDOUT}


def read_key(path):
    if path:
        key = Path(path).expanduser().read_text(encoding="utf-8").strip()
    else:
        key = os.environ.pop("DEEPSEEK_API_KEY", "")
    if not key:
        raise SystemExit("missing API key: use --api-key-file or DEEPSEEK_API_KEY")
    return key


def main():
    cli = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    cli.add_argument("--suite", choices=SUITES, default="ops")
    cli.add_argument("--arms", default="B,C,C3", help="A,B,C,C3 (C3 = C + --repeat-warn --done-checklist)")
    cli.add_argument("--repeats", type=int, default=5)
    cli.add_argument("--rates", type=float, nargs=3, required=True, metavar=("MISS", "HIT", "OUT"))
    cli.add_argument("--model", default="deepseek-flash")
    cli.add_argument("--build", required=True)
    cli.add_argument("--base-url", default=base.PROVIDERS["deepseek"][1])
    cli.add_argument("--bin-dir", type=os.path.abspath, default=base.DEFAULT_BIN_DIR)
    cli.add_argument("--api-key-file")
    cli.add_argument("--report", required=True)
    cli.add_argument("--resume", action="store_true")
    cli.add_argument("--limit-tasks", type=int, help="first N tasks only, for a cheap trial run")
    cli.add_argument("--dry-run", action="store_true", help="print the plan and job count; no model calls")
    args = cli.parse_args()

    tasks = SUITES[args.suite][:args.limit_tasks]
    spec = p0_eval.plan(tasks, rates=args.rates, arms=args.arms, repeats=args.repeats,
                        model=args.model, split="smoke", build=args.build)
    jobs = list(p0_eval.schedule(spec))
    print(f"plan {p0_eval.digest(spec)[:12]}: {len(tasks)} tasks x {len(spec['arms'])} arms x "
          f"{spec['repeats']} repeats = {len(jobs)} trials", flush=True)
    if args.dry_run:
        return
    if set(spec["arms"]) - {"A", "B"}:
        base.check_binaries(args.bin_dir)

    report = Path(args.report)
    records, errors = [], []
    if report.exists():
        if not args.resume:
            raise SystemExit("report exists; use --resume or choose a new path")
        old = json.loads(report.read_text(encoding="utf-8"))
        if old["spec"] != spec:
            raise SystemExit("report was made from a different plan")
        records, errors = old["records"], []
    done = {(r["case"], r["repeat"], r["arm"]) for r in records}
    lookup = {t["id"]: t for t in tasks}
    by_key = {c["key"]: t["id"] for c, t in zip(spec["cases"], tasks)}
    key = read_key(args.api_key_file)

    for index, job in enumerate(jobs, 1):
        if job in done:
            continue
        task = lookup[by_key[job[0]]]
        try:
            measured = p0_eval.trial(task, job[2], spec["model"], args.base_url, key, args.bin_dir, actions=True)
            records.append(p0_eval.record(spec, job, measured))
            used = Counter(a["action"] for a in measured["actions"])
            print(f"[{index}/{len(jobs)}] {task['id']} r{job[1]} {job[2]} pass={measured['passed']} "
                  f"turns={measured['turns']} {dict(used)}", flush=True)
        except Exception as exc:  # keep going: one broken trial must not lose the rest
            errors.append({"case": task["id"], "repeat": job[1], "arm": job[2],
                           "error": f"{type(exc).__name__}: {exc}"})
            print(f"[{index}/{len(jobs)}] {task['id']} r{job[1]} {job[2]} ERROR {type(exc).__name__}", flush=True)
        payload = {"spec": spec, "records": records, "errors": errors}
        if len(records) == len(jobs):
            payload["report"] = p0_eval.summarize(spec, records)
        tmp = report.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        os.replace(tmp, report)


if __name__ == "__main__":
    main()
