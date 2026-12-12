#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
P0 Real LLM Benchmark Harness (DeepSeek / OpenAI-compatible)
Run on a disposable Linux runner with Python 3 and the Ferrite binaries.
Both arms can execute model-generated shell commands in their fixture workspaces.
Runs identical self-contained Ops and Code tasks side-by-side against:
  1) Baseline Agent: Standard Chat Completions multi-turn tool-calling agent
     (run_shell, read_file, write_file, done)
  2) Ferrite Runtime: Live `ferrited --llm deepseek|openai` + `ferctl`

Records real API usage (`prompt_tokens`, `cached_tokens`, `completion_tokens`),
wall-clock latency, turns, and post-run verification pass/fail.
"""

import argparse
import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from urllib import request as urllib_request
from urllib.error import HTTPError

from real_llm_cases import SCENARIOS


SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(SCRIPT_DIR)
DEFAULT_BIN_DIR = os.path.join(REPO_ROOT, "target/debug")
MAX_TURNS = 64
DEFAULT_REPEAT_LIMIT = 3
REPEATED_ACTION = "E:REPEATED_ACTION"
PROVIDERS = {
    "deepseek": ("DEEPSEEK_API_KEY", "https://api.deepseek.com/v1"),
    "openai": ("OPENAI_API_KEY", "https://api.openai.com/v1"),
}


BASELINE_SYSTEM_PROMPT = (
    "You are a systems engineer and software developer. "
    "Use the provided tools (run_shell, read_file, write_file) to inspect files, "
    "diagnose issues, or fix and test code inside the current workspace directory. "
    "Call only one tool per response. Use read_file for complete file reads. "
    "Use a separate tool call for each independent step. "
    "Once you have completed the task and verified your answer or fix, call the `done` tool "
    "with a concise final summary containing the exact findings or results."
)

BASELINE_TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "run_shell",
            "description": "Execute a shell command in the workspace directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to run via sh -c.",
                    }
                },
                "required": ["command"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file inside the workspace directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to file in workspace.",
                    }
                },
                "required": ["path"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "write_file",
            "description": "Overwrite a file inside the workspace directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path to file in workspace.",
                    },
                    "content": {
                        "type": "string",
                        "description": "Full updated file content.",
                    },
                },
                "required": ["path", "content"],
            },
        },
    },
    {
        "type": "function",
        "function": {
            "name": "done",
            "description": "Finish the task and report the concise summary.",
            "parameters": {
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Concise final summary with verified facts/results.",
                    }
                },
                "required": ["summary"],
            },
        },
    },
]


# ---------------------------------------------------------------------------
# Usage extraction & Baseline Tool-Calling Runner
# ---------------------------------------------------------------------------

def extract_usage_from_response(resp_json):
    usage = resp_json.get("usage")
    if not isinstance(usage, dict):
        raise ValueError("completion omitted usage")
    prompt_tok = usage.get("prompt_tokens")
    details = usage.get("prompt_tokens_details") or {}
    cached_tok = details.get("cached_tokens")
    if cached_tok is None:
        cached_tok = usage.get("prompt_cache_hit_tokens", 0)
    completion_tok = usage.get("completion_tokens")
    validate_usage(prompt_tok, cached_tok, completion_tok)
    return prompt_tok, cached_tok, completion_tok


def validate_usage(prompt, cached, output):
    if (
        any(type(value) is not int for value in (prompt, cached, output))
        or prompt <= 0
        or not 0 <= cached <= prompt
        or output < 0
    ):
        raise ValueError("invalid or missing token counts")


def post_chat_completion(base_url, api_key, payload, timeout=60):
    url = base_url.rstrip("/") + "/chat/completions"
    data = json.dumps(payload).encode("utf-8")
    req = urllib_request.Request(
        url,
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer %s" % api_key,
        },
    )
    try:
        with urllib_request.urlopen(req, timeout=timeout) as resp:
            return json.load(resp)
    except HTTPError as e:
        raise RuntimeError("model API returned HTTP %s" % e.code) from e


def safe_ws_path(ws, rel_path):
    abs_ws = os.path.realpath(ws)
    target = os.path.realpath(os.path.join(abs_ws, rel_path))
    if os.path.commonpath([abs_ws, target]) != abs_ws:
        raise ValueError("path escapes workspace: %s" % rel_path)
    return target


def exec_baseline_tool(ws, name, args):
    if name == "run_shell":
        cmd = args.get("command", "")
        proc = subprocess.run(
            ["sh", "-c", cmd],
            cwd=ws,
            env={"PATH": os.environ.get("PATH", os.defpath), "LANG": "C.UTF-8"},
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=60,
        )
        text = proc.stdout.decode("utf-8", "replace")
        # Keep raw output realistic without exceeding chat API limits on huge files
        if len(text) > 120000:
            text = text[:120000] + "\n...[truncated at 120000 chars]..."
        return "exit=%d\n%s" % (proc.returncode, text)
    if name == "read_file":
        p = safe_ws_path(ws, args.get("path", ""))
        if not os.path.isfile(p):
            return "ERROR: file not found: %s" % args.get("path", "")
        with open(p, "rb") as f:
            raw = f.read()
        return raw.decode("utf-8", "replace")
    if name == "write_file":
        p = safe_ws_path(ws, args.get("path", ""))
        parent = os.path.dirname(p)
        if not os.path.exists(parent):
            os.makedirs(parent)
        content = args.get("content", "")
        if isinstance(content, bytes):
            data = content
        else:
            data = content.encode("utf-8")
        with open(p, "wb") as f:
            f.write(data)
        return "wrote %d bytes to %s" % (len(data), args.get("path", ""))
    return "ERROR: unknown tool %s" % name


def run_baseline_scenario(sc, base_url, api_key, model, cache_weight, trace=False,
                          repeat_limit=DEFAULT_REPEAT_LIMIT):
    ws = tempfile.mkdtemp(prefix="ferrite-real-base-")
    try:
        sc["setup"](ws)
        messages = [
            {"role": "system", "content": BASELINE_SYSTEM_PROMPT},
            {"role": "user", "content": sc["goal"]},
        ]
        turns = 0
        prompt_total = 0
        cached_total = 0
        output_total = 0
        summary = ""
        status = "TurnLimit"
        previous_action = None
        streak = 0
        turn_trace = []
        t0 = time.monotonic()

        for _ in range(MAX_TURNS):
            turns += 1
            payload = {
                "model": model,
                "temperature": 0,
                "max_tokens": 1024,
                "messages": messages,
                "tools": BASELINE_TOOLS,
                "tool_choice": "required",
            }
            resp = post_chat_completion(base_url, api_key, payload)
            p_tok, c_tok, o_tok = extract_usage_from_response(resp)
            prompt_total += p_tok
            cached_total += c_tok
            output_total += o_tok

            msg = resp["choices"][0]["message"]
            messages.append(msg)
            tool_calls = msg.get("tool_calls") or []
            selected_action = None
            if trace:
                trace_turn = {
                    "turn": turns, "input": p_tok, "cached": c_tok, "output": o_tok,
                    "tools": [],
                }
                turn_trace.append(trace_turn)
            if not tool_calls:
                messages.append({"role": "user", "content": "Call one tool, or done if complete."})
            for i, tc in enumerate(tool_calls):
                fn_name = tc["function"]["name"]
                raw_args = tc["function"].get("arguments") or "{}"
                fn_args = None
                executed = False
                try:
                    fn_args = json.loads(raw_args)
                    if not isinstance(fn_args, dict):
                        raise ValueError("tool arguments must be an object")
                    if i:
                        tool_out = "ERROR: only the first tool call in each response is executed."
                    elif fn_name == "done":
                        summary = fn_args["summary"]
                        if not isinstance(summary, str) or not summary.strip():
                            raise ValueError("done requires a summary")
                        tool_out = "done recorded"
                        status = "Completed"
                        executed = True
                    else:
                        selected_action = (fn_name, json.dumps(fn_args, sort_keys=True))
                        streak = streak + 1 if selected_action == previous_action else 1
                        if streak >= repeat_limit:
                            status = "RepeatedAction"
                            summary = "{} stopped before consecutive occurrence {}".format(
                                REPEATED_ACTION, repeat_limit,
                            )
                            tool_out = summary
                        else:
                            executed = True
                            tool_out = exec_baseline_tool(ws, fn_name, fn_args)
                except (KeyError, OSError, TypeError, ValueError, subprocess.TimeoutExpired) as ex:
                    tool_out = "ERROR: %s" % ex
                if trace:
                    details = {
                        "name": fn_name, "executed": executed,
                        "result_bytes": len(tool_out.encode("utf-8")),
                    }
                    if isinstance(fn_args, dict):
                        for key in ("path", "command"):
                            if key in fn_args:
                                details[key] = fn_args[key]
                    trace_turn["tools"].append(details)
                messages.append(
                    {
                        "role": "tool",
                        "tool_call_id": tc["id"],
                        "content": tool_out,
                    }
                )
            previous_action = selected_action
            if status != "TurnLimit":
                break

        elapsed = time.monotonic() - t0
        measured = result(
            turns, prompt_total, cached_total, output_total, cache_weight, elapsed,
            status == "Completed" and bool(sc["verify"](ws, summary)), status, summary,
        )
        if trace:
            measured["turn_trace"] = turn_trace
        return measured
    finally:
        shutil.rmtree(ws, ignore_errors=True)


# ---------------------------------------------------------------------------
# Ferrite Daemon Runner & Timeline Usage Parser
# ---------------------------------------------------------------------------

def parse_ferrite_timeline_usage(timeline_text):
    requests = {}
    outputs = {}
    for line in timeline_text.splitlines():
        m_req = re.fullmatch(r"\[\d+\] LlmRequest turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m_req:
            turn, prompt, cached = map(int, m_req.groups())
            if turn in requests:
                raise ValueError("duplicate Ferrite LlmRequest")
            requests[turn] = (prompt, cached)
            continue
        m_resp = re.match(r"^\[\d+\] LlmResponse turn=(\d+) out=(\d+) text=", line)
        if m_resp:
            turn, output = map(int, m_resp.groups())
            if turn in outputs:
                raise ValueError("duplicate Ferrite LlmResponse")
            outputs[turn] = output
    if not requests or requests.keys() != outputs.keys():
        raise ValueError("missing Ferrite usage records")
    for turn, (prompt, cached) in requests.items():
        validate_usage(prompt, cached, outputs[turn])
    return (
        len(requests), sum(prompt for prompt, cached in requests.values()),
        sum(cached for prompt, cached in requests.values()), sum(outputs.values()),
    )


def parse_ferrite_status_summary(status_text):
    match = re.search(
        r"^task=\S+ status=(\S+) turns=(\d+) steps=\d+ summary=([\s\S]*)",
        status_text, re.MULTILINE,
    )
    if not match:
        raise ValueError("could not read Ferrite task status")
    status, turns, summary = match.groups()
    return status, int(turns), summary.strip()


def result(turns, prompt, cached, output, weight, elapsed, passed, status, summary):
    return {
        "turns": turns,
        "prompt_tokens": prompt,
        "cached_tokens": cached,
        "uncached_tokens": prompt - cached,
        "output_tokens": output,
        "eff_input_tokens": prompt - cached + weight * cached,
        "elapsed_s": round(elapsed, 3),
        "passed": passed,
        "status": status,
        "summary": summary,
    }


def wait_sock(sock, daemon):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and daemon.poll() is None:
        if os.path.exists(sock):
            return
        time.sleep(0.03)
    raise RuntimeError("ferrited socket did not appear (exit=%s)" % daemon.poll())


def run_ferrite_scenario(sc, provider, base_url, api_key, model, cache_weight, bin_dir,
                         trace=False, repeat_limit=DEFAULT_REPEAT_LIMIT):
    ferrited = os.path.join(bin_dir, "ferrited")
    ferctl = os.path.join(bin_dir, "ferctl")
    with tempfile.TemporaryDirectory(prefix="fe-p0-") as root:
        ws = os.path.join(root, "ws")
        data_dir = os.path.join(root, "data")
        sock = os.path.join(root, "f.sock")
        os.mkdir(ws)
        sc["setup"](ws)

        env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "LANG": "C.UTF-8",
            PROVIDERS[provider][0]: api_key,
        }
        for key in ("SSL_CERT_FILE", "SSL_CERT_DIR", "HTTPS_PROXY", "NO_PROXY"):
            if key in os.environ:
                env[key] = os.environ[key]

        with open(os.path.join(root, "ferrited.log"), "wb") as log:
            daemon = subprocess.Popen(
                [
                    ferrited, "--socket", sock, "--data-dir", data_dir, "--workspace", ws,
                    "--llm", provider, "--model", model, "--base-url", base_url,
                    "--repeat-limit", str(repeat_limit),
                ],
                cwd=ws, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
            )
            try:
                wait_sock(sock, daemon)
                t0 = time.monotonic()
                completed = subprocess.run(
                    [ferctl, "--socket", sock, "run", "--wait", sc["goal"]],
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=600,
                )
                elapsed = time.monotonic() - t0
                run_output = completed.stdout.decode("utf-8", "replace")
                submitted = re.match(r"submitted (t-\d+)\n", run_output)
                if not submitted:
                    raise RuntimeError("ferctl could not submit the task (exit=%d)" % completed.returncode)
                task_id = submitted.group(1)
                status, reported_turns, summary = parse_ferrite_status_summary(run_output)
                if status == "Failed" and "llm" in summary.lower():
                    raise RuntimeError("Ferrite reported a model call failure")
                if status == "Failed" and summary.startswith(REPEATED_ACTION):
                    status = "RepeatedAction"

                timeline = subprocess.check_output(
                    [ferctl, "--socket", sock, "timeline", task_id],
                    stderr=subprocess.PIPE, timeout=10,
                ).decode("utf-8", "replace")
                turns, prompt, cached, output = parse_ferrite_timeline_usage(timeline)
                if turns != reported_turns:
                    raise ValueError("Ferrite turn count differs from usage records")
                measured = result(
                    turns, prompt, cached, output, cache_weight, elapsed,
                    status == "Completed" and bool(sc["verify"](ws, summary)),
                    status, summary,
                )
                if trace:
                    measured["timeline"] = timeline
                return measured
            finally:
                # Also stop any shell commands still running in the daemon's group.
                try:
                    os.killpg(daemon.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                daemon.wait(timeout=10)


def check_binaries(bin_dir):
    for name in ("ferrited", "ferctl"):
        binary = os.path.join(bin_dir, name)
        subprocess.run(
            [binary, "--help"], check=True, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, timeout=10,
        )


def run_dry_run_checks(scenarios):
    sample_ds = {
        "usage": {
            "prompt_tokens": 1000,
            "prompt_cache_hit_tokens": 800,
            "completion_tokens": 60,
        },
    }
    assert extract_usage_from_response(sample_ds) == (1000, 800, 60)
    assert extract_usage_from_response({"usage": {
        "prompt_tokens": 850, "prompt_tokens_details": {"cached_tokens": 500},
        "completion_tokens": 40,
    }}) == (850, 500, 40)
    timeline = (
        "[1] LlmRequest turn=1 in=850 cached=500\n"
        "[2] LlmResponse turn=1 out=40 text=done ok\n"
        "   Unstructured text mentioning LlmRequest turn=90 in=999 cached=0\n"
    )
    assert parse_ferrite_timeline_usage(timeline) == (1, 850, 500, 40)
    assert parse_ferrite_status_summary("task=t-1 status=Completed turns=1 steps=1 summary=ok\ndone") == (
        "Completed", 1, "ok\ndone",
    )
    for invalid, parse in (({}, extract_usage_from_response), ("", parse_ferrite_timeline_usage)):
        try:
            parse(invalid)
        except ValueError:
            pass
        else:
            raise AssertionError("missing usage was accepted")
    for sc in scenarios:
        with tempfile.TemporaryDirectory(prefix="fe-p0-dry-") as ws:
            sc["setup"](ws)
            if sc["verify"](ws, ""):
                raise AssertionError("untouched fixture passed %s" % sc["id"])

    print("DRY RUN PASSED: %d fixtures, both usage formats, and CLI binaries." % len(scenarios))


def collect_run(run, *args):
    try:
        return run(*args)
    except (KeyError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        return {"error": "{}: {}".format(type(exc).__name__, exc)}


def reduction(reference, candidate):
    return 1 - candidate / reference if reference > 0 else None


def percent(value):
    return "{:.1%}".format(value) if value is not None else "n/a"


def summarize_suite(rows, suite, token_target, turn_target):
    selected = [row for row in rows if row["suite"] == suite]
    expected_ids = {sc["id"] for sc in SCENARIOS if sc["suite"] == suite}
    expected = len(expected_ids)
    complete = len(selected) == expected and {row["id"] for row in selected} == expected_ids
    paired = [row for row in selected if all("error" not in row[arm] for arm in ("baseline", "ferrite"))]
    summary = {
        "tasks": len(selected),
        "expected_tasks": expected,
        "measured_pairs": len(paired),
        "baseline_complete": complete and all("error" not in row["baseline"] for row in selected),
        "token_reduction_target": token_target,
        "turn_reduction_target": turn_target,
        "acceptance_met": None,
    }
    for arm in ("baseline", "ferrite"):
        measured = [row[arm] for row in paired]
        summary[arm] = {metric: sum(value[metric] for value in measured) for metric in (
            "turns", "prompt_tokens", "cached_tokens", "uncached_tokens",
            "output_tokens", "eff_input_tokens", "elapsed_s", "passed",
        )}
    summary["failed_case_ids"] = {
        arm: [row["id"] for row in selected if "error" in row[arm] or not row[arm]["passed"]]
        for arm in ("baseline", "ferrite")
    }
    # This diagnostic does not change the all-pairs acceptance gate.
    both_passed = [row for row in paired if row["baseline"]["passed"] and row["ferrite"]["passed"]]
    summary["both_passed_sensitivity"] = {"pairs": len(both_passed)}
    for metric, key in (("turns", "turn_reduction"), ("eff_input_tokens", "input_token_reduction")):
        summary["both_passed_sensitivity"][key] = reduction(
            sum(row["baseline"][metric] for row in both_passed),
            sum(row["ferrite"][metric] for row in both_passed),
        )
    baseline = summary["baseline"]
    ferrite = summary["ferrite"]
    if paired:
        summary["input_token_reduction"] = reduction(baseline["eff_input_tokens"], ferrite["eff_input_tokens"])
        summary["turn_reduction"] = reduction(baseline["turns"], ferrite["turns"])
    if paired and complete and len(paired) == expected:
        tokens = summary["input_token_reduction"]
        turns = summary["turn_reduction"]
        summary["acceptance_met"] = (
            tokens is not None and tokens >= token_target
            and turns is not None and turns >= turn_target
            and ferrite["passed"] >= baseline["passed"]
            and baseline["passed"] > 0
        )
    return summary


def write_report(args, rows):
    suites = {
        "ops": summarize_suite(rows, "ops", 0.60, 0.50),
        "code": summarize_suite(rows, "code", 0.40, 0.30),
    }
    report = {
        "provider": args.provider,
        "model": args.model,
        "cache_weight": args.cache_weight,
        "repeat_limit": args.repeat_limit,
        "suites": suites,
        "results": rows,
    }
    temporary = args.report + ".tmp"
    with open(temporary, "w", encoding="utf-8") as output:
        json.dump(report, output, indent=2)
        output.write("\n")
    os.replace(temporary, args.report)
    return suites


def main():
    parser = argparse.ArgumentParser(description="Ferrite P0 real LLM benchmark harness")
    parser.add_argument("--provider", choices=PROVIDERS, default="deepseek")
    parser.add_argument("--model", help="model ID sent to both arms (required for a live run)")
    parser.add_argument("--base-url", help="OpenAI-compatible API base URL")
    parser.add_argument("--suite", choices=["ops", "code", "all"], default="all")
    parser.add_argument("--scenario", action="append", choices=[sc["id"] for sc in SCENARIOS])
    parser.add_argument("--cache-weight", type=float, default=0.1, help="cached input cost ratio")
    parser.add_argument("--repeat-limit", type=int, default=DEFAULT_REPEAT_LIMIT,
                        help="stop before executing the Nth identical consecutive action in either arm")
    parser.add_argument("--bin-dir", type=os.path.abspath, default=DEFAULT_BIN_DIR)
    parser.add_argument("--report", default=os.path.join(tempfile.gettempdir(), "ferrite-real-bench-report.json"))
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--trace", action="store_true", help="include tool actions and Ferrite timelines in the report")
    args = parser.parse_args()

    if not 0 < args.cache_weight <= 1 or not math.isfinite(args.cache_weight):
        parser.error("--cache-weight must be greater than zero and at most one")
    if not 2 <= args.repeat_limit < 2 ** 32:
        parser.error("--repeat-limit must be an integer from 2 to 4294967295")
    selected = [
        sc for sc in SCENARIOS
        if (args.suite == "all" or sc["suite"] == args.suite)
        and (not args.scenario or sc["id"] in args.scenario)
    ]
    if not selected:
        parser.error("no scenarios match the selection")
    if not args.dry_run and not args.model:
        parser.error("--model is required for live runs")
    try:
        check_binaries(args.bin_dir)
    except (OSError, subprocess.SubprocessError) as exc:
        parser.error("could not run the Linux binaries: {}".format(exc))
    if args.dry_run:
        run_dry_run_checks(selected)
        return 0

    key_name, default_url = PROVIDERS[args.provider]
    api_key = os.environ.get(key_name)
    if not api_key:
        parser.error("{} must be set in the environment".format(key_name))
    base_url = args.base_url or default_url

    rows = []
    for i, sc in enumerate(SCENARIOS):
        if sc not in selected:
            continue
        row = {"id": sc["id"], "suite": sc["suite"]}
        runs = [
            ("baseline", run_baseline_scenario, (
                sc, base_url, api_key, args.model, args.cache_weight, args.trace, args.repeat_limit,
            )),
            ("ferrite", run_ferrite_scenario, (
                sc, args.provider, base_url, api_key, args.model, args.cache_weight, args.bin_dir,
                args.trace, args.repeat_limit,
            )),
        ]
        # Keep the runner order consistent between full and filtered runs.
        if i % 2:
            runs.reverse()
        for arm, run, params in runs:
            print("Running {} ({})...".format(sc["id"], arm), flush=True)
            measured = row[arm] = collect_run(run, *params)
            if "error" in measured:
                print("  {}".format(measured["error"]), flush=True)
            else:
                print(
                    "  turns={turns} input={prompt_tokens} cached={cached_tokens} "
                    "output={output_tokens} effective={eff_input_tokens:.1f} "
                    "elapsed={elapsed_s:.2f}s passed={passed}".format(**measured),
                    flush=True,
                )
        rows.append(row)
        suites = write_report(args, rows)

    for suite, metrics in suites.items():
        if metrics["tasks"]:
            print("{}: {}/{} measured pairs, acceptance={}".format(
                suite, metrics["measured_pairs"], metrics["expected_tasks"], metrics["acceptance_met"],
            ))
            if metrics["measured_pairs"]:
                print("  effective input reduction={}, turn reduction={}, "
                      "baseline passes={}, Ferrite passes={}".format(
                    percent(metrics["input_token_reduction"]), percent(metrics["turn_reduction"]),
                    metrics["baseline"]["passed"], metrics["ferrite"]["passed"],
                ))
                sensitivity = metrics["both_passed_sensitivity"]
                if sensitivity["pairs"] < metrics["measured_pairs"]:
                    print(
                        "  both-pass sensitivity ({} pairs, not the acceptance gate): "
                        "effective input reduction={}, turn reduction={}; failed cases={}".format(
                            sensitivity["pairs"], percent(sensitivity["input_token_reduction"]),
                            percent(sensitivity["turn_reduction"]), metrics["failed_case_ids"],
                        )
                    )
    print("Report written to {}".format(args.report))
    return int(any("error" in row[arm] for row in rows for arm in ("baseline", "ferrite")))


if __name__ == "__main__":
    sys.exit(main())
