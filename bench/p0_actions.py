"""Map one billable model reply to one action. Never emit source, arguments or output."""
import json
import re

TOOLS = {"run_shell": "exec", "read_file": "read", "write_file": "write",
         "edit_file": "patch", "repo_map": "outline", "search": "find",
         "mem.read": "mem_read", "B:": "batch"}
ACTIONS = {"exec", "read", "write", "patch", "find", "outline", "mem_read",
           "probe", "explore", "patch_check", "check", "batch", "done", "other", "none"}
OUTCOMES = {"ok", "error", "repeated", "rejected", "timeout", "truncated", "blocked",
            "check_required", "no_change", "stale", "ambiguous", "not_found",
            "already_read", "no_step", "check_failed"}
TOKENS = ("prompt_tokens", "cached_tokens", "output_tokens")


def row(n, action, outcome, prompt, cached, output):
    from real_llm_bench import validate_usage
    validate_usage(prompt, cached, output)
    if type(n) != int or n < 1 or action not in ACTIONS or outcome not in OUTCOMES:
        raise ValueError("bad action measurement")
    return dict(turn=n, action=action, outcome=outcome, prompt_tokens=prompt,
                cached_tokens=cached, output_tokens=output)


def verify(turns, record):
    if type(turns) is not list or len(turns) != record["turns"]:
        raise ValueError("missing or extra action")
    for i, t in enumerate(turns, 1):
        if type(t.get("turn")) != int or t != row(i, t["action"], t["outcome"], *(t[k] for k in TOKENS)):
            raise ValueError("unexpected fields or order")
    if any(sum(t[k] for t in turns) != record[k] for k in TOKENS):
        raise ValueError("per-action token totals differ")
    return turns


def baseline(trace):
    rows = []
    for t in trace:
        first = next(iter(t["tools"]), None)
        name = first["name"] if first else "none"
        action = TOOLS.get(name, "done" if name == "done" else "other") if first else "none"
        outcome = "truncated" if t.get("truncated") else first["outcome"] if first else "rejected"
        rows.append(row(t["turn"], action, outcome, t["input"], t["cached"], t["output"]))
    return rows


def _action(text, mode):
    if mode == "native":
        try:
            fn = json.loads(text.removeprefix("FC:"))["function"]
            name = fn["name"]
            if name == "patch" and json.loads(fn["arguments"]).get("check"):
                return "patch_check"
            return name if name in ACTIONS else "other"
        except (ValueError, TypeError, KeyError, AttributeError):
            return "none"
    text = text.strip()
    if text.startswith("B:"):
        return "batch"
    name = next(iter(text.split(None, 1)), "none")
    if name == "patch" and re.search(r"\bcheck=", text.partition("\n")[0]):
        return "patch_check"
    return TOOLS.get(name, name if name in ACTIONS else "other")


def _outcome(action, steps, status, raw_text=""):
    # Only inspect system-provided prefixes. A successful read can contain arbitrary E: text.
    outcome = "no_step"
    for kind, detail in steps:
        if kind == "TaskFinished":
            if re.match(r"status=\S+ E:(?:REPEATED_ACTION|NO_PROGRESS)\b", detail):
                return "repeated"
            if detail.split(" ", 1)[0].lower() == "status=completed":
                return "ok"
        elif kind == "CompletionReview":
            reason = detail.partition(" ")[2]
            if reason != "ok":
                return "check_required" if reason.startswith("E:CHECK_REQUIRED") else "error"
        elif kind == "BatchExecuted" and re.match(r"seq=\d+ executed=\d+/\d+ hit_rate=\S+ blocked=Some", detail):
            return "blocked"
        elif kind == "StepEnd":
            match = re.match(r"seq=\d+ outcome=(\S+) rc=(\S+) handle=\S+ digest=(.*)", detail, re.S)
            if not match:
                raise ValueError("unknown StepEnd format")
            code, rc, digest = match.groups()
            if code == "ok" and rc in ("Some(0)", "None"):
                if outcome == "no_step":
                    outcome = "ok"
                continue
            if "TIMEOUT" in code:
                return "timeout"
            outcome = "error"
            if action in ("patch", "patch_check", "write", "read"):
                for prefix, reason in (("E:PATCH_NO_CHANGE", "no_change"), ("E:STALE", "stale"),
                                       ("E:PATCH_AMBIGUOUS", "ambiguous"), ("E:AMBIGUOUS", "ambiguous"),
                                       ("E:PATCH_NO_MATCH", "not_found"), ("E:SYMBOL_NOT_FOUND", "not_found"),
                                       ("E:NOT_FOUND", "not_found"), ("E:ALREADY_READ", "already_read")):
                    if digest.startswith(prefix):
                        return reason
            if action == "check":
                outcome = "check_failed"
    if status == "RepeatedAction":
        return "repeated"
    if outcome == "no_step" and action == "none":
        if raw_text.startswith("FC:rejected:E:OUTPUT_LIMIT"):
            return "truncated"
        return "rejected"
    return outcome


def ferrite(events, mode, status):
    # Consume the CLI's structured event boundaries, never split embedded newlines.
    turns = []
    started = {}
    sub_count = {}
    previous = -1
    for event in events:
        seq, kind, detail = event["seq"], event["kind"], event["detail"]
        if type(seq) != int or seq <= previous:
            raise ValueError("timeline out of order")
        previous = seq
        if kind == "LlmRequest":
            m = re.fullmatch(r"turn=(\d+) in=(\d+) cached=(\d+)", detail)
            if not m or int(m[1]) != len(turns)+1:
                raise ValueError("missing or duplicate request")
            turns.append([int(m[2]), int(m[3]), None, None, [], ""])
        elif kind == "LlmResponse":
            m = re.fullmatch(r"turn=(\d+) out=(\d+) text=(.*)", detail, re.S)
            if not m or not turns or int(m[1]) != len(turns) or turns[-1][2] is not None:
                raise ValueError("missing or duplicate response")
            turns[-1][2:4] = [int(m[2]), _action(m[3], mode)]
            turns[-1][5] = m[3]
        elif kind == "ExploreLlmRequest":
            # Explore sub-turns are billable model calls and advance the parent's
            # turn counter, so each one is a row of its own and is never dropped.
            m = re.fullmatch(r"parent_seq=(\d+) sub_turn=(\d+) in=(\d+) cached=(\d+)", detail)
            if not m or int(m[2]) != sub_count.get(m[1], 0)+1 or (turns and turns[-1][2] is None):
                raise ValueError("missing or duplicate explore request")
            sub_count[m[1]] = int(m[2])
            turns.append([int(m[3]), int(m[4]), None, None, [], ""])
        elif kind == "ExploreLlmResponse":
            m = re.fullmatch(r"parent_seq=(\d+) sub_turn=(\d+) out=(\d+) text=(.*)", detail, re.S)
            if not m or not turns or turns[-1][2] is not None or int(m[2]) != sub_count.get(m[1], 0):
                raise ValueError("missing or duplicate explore response")
            turns[-1][2:4] = [int(m[3]), _action(m[4], mode)]
            turns[-1][5] = m[4]
        elif kind == "ExploreStep":
            m = re.fullmatch(r"parent_seq=\d+ sub_seq=\d+ outcome=(\S+) rc=(\S+) cmd=.*", detail, re.S)
            if not m or not turns:
                raise ValueError("invalid explore step")
            turns[-1][4].append(("StepEnd", f"seq=0 outcome={m[1]} rc={m[2]} handle=None digest="))
        elif turns:
            # A background process can finish after an intervening read. Its
            # exit code belongs to the initiating turn, not the later request.
            dest = turns[-1][4]
            if kind in ("StepBegin", "StepEnd"):
                m = re.match(r"seq=(\d+) ", detail)
                if not m:
                    raise ValueError("invalid step sequence")
                if kind == "StepBegin":
                    if m[1] in started:
                        raise ValueError("duplicate step start")
                    started[m[1]] = dest
                else:
                    dest = started.pop(m[1], dest)
            dest.append((kind, detail))
    if not turns or any(t[2] is None for t in turns):
        raise ValueError("incomplete timeline")
    return [row(i, action, _outcome(action, steps, status if i == len(turns) else None, raw_text), p, c, o)
            for i, (p, c, o, action, steps, raw_text) in enumerate(turns, 1)]


def summarize(rows, rates):
    groups = {}
    for r in rows:
        for t in r["actions"]:
            g = groups.setdefault(t["action"], dict(turns=0, outcomes={}, **dict.fromkeys(TOKENS, 0)))
            g["turns"] += 1
            g["outcomes"][t["outcome"]] = g["outcomes"].get(t["outcome"], 0) + 1
            for k in TOKENS:
                g[k] += t[k]
    for g in groups.values():
        p, c, o = (g[k] for k in TOKENS)
        g["usd"] = ((p-c)*rates[0] + c*rates[1] + o*rates[2]) / 1e6
    return groups
