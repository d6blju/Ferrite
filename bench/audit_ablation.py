"""Export numeric evidence for the isolated BC and B/C1/C2 dev pilots. No raw command text."""
import argparse
from collections import Counter
import csv
import json
from pathlib import Path

import audit_public


def diagnostics(folder, attempt):
    activity = [json.loads(line) for line in (folder / "activity.jsonl").read_text().splitlines()]
    if len(activity) != attempt["turns"]:
        raise ValueError("activity count differs from relay")
    commands = json.loads((folder / "commands.json").read_bytes())
    progress = json.loads((folder / "progress.json").read_bytes())
    flags = [f for _, name, f in activity if name == "exec"]
    stats = dict(first_saved_s=progress["first_s"], changes=progress["changes"],
                 multi_tool=sum(f["n"] > 1 for _, _, f in activity),
                 output_limit=sum(f["limited"] for _, _, f in activity))
    if attempt["arm"] == "B":
        if commands:
            raise ValueError("unexpected daemon events for baseline")
        return stats
    local = [c for c in commands if c["kind"] == "exec"]
    counts = Counter(c["status"] for c in local)
    if attempt["arm"] == "C1" and (counts["background"] or counts["deferred"]):
        raise ValueError("sync arm used background dispatch")
    # A relay turn can be billed after the worker deadline. Don't infer a
    # rejected action from the absence of a corresponding process event.
    stats.update(exec_first=len(flags), exec_wait=sum(bool(f.get("wait")) for f in flags),
                 multiline=sum(bool(f.get("multi")) for f in flags),
                 distinct_requested=len({f["fingerprint"] for f in flags if "fingerprint" in f}),
                 distinct_started=len({c["command"] for c in local if c["status"] == "spawned"}),
                 other_spawned=sum(c["kind"] != "exec" and c["status"] == "spawned" for c in commands))
    for status in ("spawned", "ok", "error", "timeout", "background", "deferred", "denied",
                   "repeated", "retry_skipped", "approval_required", "interrupted"):
        stats["exec_" + status] = counts[status]
    ends = [c for c in local if c["status"] in ("ok", "error", "timeout")]
    stats.update(changed=sum(c["changed"] is True for c in ends),
                 unknown=sum(c["changed"] is None for c in ends),
                 longest_ms=max((c["ms"] for c in ends), default=None))
    stats["over_2s"] = sum(c["ms"] > 2000 for c in ends)
    # Count the billed suffix only when both command identity and unchanged
    # result are corroborated by the worker. No inference about other turns.
    stats["repeat_tail_tokens"] = 0
    if attempt["termination"] == "repeated" and counts["repeated"]:
        tail = activity[-3:]
        suffix = [c for c in local if c["status"] != "spawned"][-3:]
        if (len(tail) == 3 and len(suffix) == 3
                and all(name == "exec" and f["n"] == 1 and f.get("fingerprint") for _, name, f in tail)
                and len({f["fingerprint"] for _, _, f in tail}) == 1
                and len({c["command"] for c in suffix}) == 1
                and [c["status"] for c in suffix] == ["ok", "ok", "repeated"]
                and suffix[0]["result"] == suffix[1]["result"]
                and not any(c["changed"] is not False for c in suffix[:2])):
            calls = audit_public.usage(folder / "relay.jsonl")
            stats["repeat_tail_tokens"] = sum(p + o for p, _, o in calls[-2:])
    return stats


def risk_counts(commands):
    """Count dispatches and completed timings separately; never impute old risk levels."""
    local = [c for c in commands if c["kind"] == "exec"]
    counts = Counter()
    for c in local:
        if c["policy"] == "recovery":
            continue
        effective = c["effective"]
        if effective != max(c["declared"], c["classified"]):
            raise ValueError("risk downgrade or mismatched audit")
        if c["status"] == "spawned":
            counts[effective] += 1
            counts["raised"] += effective > c["declared"]
        if c["status"] in ("ok", "error", "timeout") and c["ms"] > 2000:
            counts["long_" + effective] += 1
            counts["long_raised"] += effective > c["declared"]
            counts["long_r2_foreground"] += c["policy"] == "r2_foreground"
            counts["long_below_grace"] += c["ms"] < c["grace_s"] * 1000
    return {k: counts[k] for k in ("R0", "R1", "R2", "R3", "raised", "long_R0", "long_R1",
                                    "long_R2", "long_raised", "long_r2_foreground", "long_below_grace")}


def export(root, catalogs, lock, out):
    evidence = audit_public.audit(root, catalogs, lock)
    plan = json.loads((root / "plan.json").read_bytes())
    if plan["arms"] not in ("BC", ["B", "C1", "C2"]) or len(plan["cases"]) != 1:
        raise ValueError("expected a single-task scheduling ablation")
    miss, hit, output = plan["usd_per_million"]
    rows = []
    for i, attempt in enumerate(evidence["attempts"]):
        row = {k: v for k, v in attempt.items() if k not in ("case", "plan")}
        p, c, o = (row[k] for k in ("prompt_tokens", "cached_tokens", "output_tokens"))
        row.update(total_tokens=p+o, estimated_usd=f"{((p-c)*miss+c*hit+o*output)/1e6:.9f}")
        folder = root / f"{i:02d}"
        row.update(diagnostics(folder, attempt))
        if plan["arms"] == "BC" and attempt["arm"] == "C":
            row.update(risk_counts(json.loads((folder / "commands.json").read_bytes())))
        rows.append(row)
    with out.open("x", encoding="utf-8", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(dict.fromkeys(k for r in rows for k in r)),
                                lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
    return evidence


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--root", type=Path, required=True)
    cli.add_argument("--catalogs", type=Path, required=True)
    cli.add_argument("--sha256", required=True)
    cli.add_argument("--out", type=Path, required=True)
    args = cli.parse_args()
    print(export(args.root, args.catalogs, args.sha256, args.out)["report"]["plan"])
