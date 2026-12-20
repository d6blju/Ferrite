"""Cross-check a P0 smoke report against the independent, sequential DeepSeek relay log."""
import argparse
import json
from pathlib import Path

import p0_eval as ev


def audit(run, lines):
    spec = run["spec"]
    if spec["split"] != "smoke" or run.get("mode") != "live" or run.get("thinking") != "disabled":
        raise ValueError("expected a non-thinking live smoke report")
    if (run["upstream_models"] != [spec["model"]] or spec["thinking"] != run["thinking"]
            or run["report"] != ev.summarize(spec, run["records"])):
        raise ValueError("report metadata or totals mismatch")
    usage = iter(line for line in lines if line.startswith("usage "))
    count = 0
    for job, record in zip(ev.schedule(spec), run["records"], strict=True):
        if job != (record["case"], record["repeat"], record["arm"]):
            raise ValueError("wrong trial order")
        totals = [0, 0, 0]
        for i in range(record["turns"]):
            line = next(usage, None)
            if not line:
                raise ValueError("missing relay usage")
            _, model, encoded = line.split(" ", 2)
            data = json.loads(encoded)
            prompt = data["prompt_tokens"]
            hit = data["prompt_cache_hit_tokens"]
            output = data["completion_tokens"]
            ev.base.validate_usage(prompt, hit, output)
            if "actions" in record:
                t = record["actions"][i]
                if (prompt, hit, output) != (t["prompt_tokens"], t["cached_tokens"], t["output_tokens"]):
                    raise ValueError("action and relay usage differ")
            if (model != spec["model"] or prompt + output != data["total_tokens"]
                    or prompt - hit != data["prompt_cache_miss_tokens"]):
                raise ValueError("unexpected model or inconsistent usage")
            count += 1
            totals[0] += prompt
            totals[1] += hit
            totals[2] += output
        if totals != [record[k] for k in ("prompt_tokens", "cached_tokens", "output_tokens")]:
            raise ValueError("trial and relay totals differ")
    if next(usage, None) is not None:
        raise ValueError("extra relay call")
    return {"requests": count, "attempts": len(run["records"]), "plan": ev.digest(spec)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--relay-log", type=Path, required=True)
    args = parser.parse_args()
    with args.relay_log.open(encoding="utf-8") as log:
        print(json.dumps(audit(json.loads(args.report.read_bytes()), log)))
