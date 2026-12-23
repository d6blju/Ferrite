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
from real_llm_holdout import HOLDOUT, SOURCE_COMMIT, with_public_tests


SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(SCRIPT_DIR)
DEFAULT_BIN_DIR = os.path.join(REPO_ROOT, "target/debug")
MAX_TURNS = 64
MAX_OUTPUT_TOKENS = 4096
MAX_CONSECUTIVE_TRUNCATIONS = 3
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


def truncated_response(choice, output_tokens):
    if choice.get("finish_reason") in ("length", "max_tokens"):
        return True
    if output_tokens < MAX_OUTPUT_TOKENS:
        return False
    # Some compatible providers omit finish_reason at the token limit. A
    # complete first call remains usable even if its size exactly fills the cap.
    calls = (choice.get("message") or {}).get("tool_calls") or []
    if not calls:
        return True
    try:
        return not isinstance(json.loads(calls[0]["function"]["arguments"]), dict)
    except (KeyError, TypeError, ValueError):
        return True


def run_baseline_scenario(sc, base_url, api_key, model, cache_weight, trace=False,
                          repeat_limit=DEFAULT_REPEAT_LIMIT, *,
                          system_prompt=BASELINE_SYSTEM_PROMPT, tools=BASELINE_TOOLS,
                          execute_tool=None, compress_history=None, disable_thinking=False):
    execute_tool = execute_tool or exec_baseline_tool
    # Public tasks may already live inside a fresh external task image.
    # Never remove an externally owned workspace.
    owns_workspace = "workspace" not in sc
    ws = tempfile.mkdtemp(prefix="ferrite-real-base-") if owns_workspace else sc["workspace"]
    try:
        sc["setup"](ws)
        messages = [
            {"role": "system", "content": system_prompt},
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
        truncations = 0
        turn_trace = []
        t0 = time.monotonic()

        for _ in range(MAX_TURNS):
            turns += 1
            if compress_history is not None:
                messages = compress_history(messages)
            payload = {
                "model": model,
                "temperature": 0,
                "max_tokens": MAX_OUTPUT_TOKENS,
                "messages": messages,
                "tools": tools,
                "tool_choice": "required",
            }
            if disable_thinking:
                payload["thinking"] = {"type": "disabled"}
            resp = post_chat_completion(base_url, api_key, payload)
            p_tok, c_tok, o_tok = extract_usage_from_response(resp)
            prompt_total += p_tok
            cached_total += c_tok
            output_total += o_tok

            choice = resp["choices"][0]
            msg = choice.get("message") or {}
            tool_calls = msg.get("tool_calls") or []
            selected_action = None
            if trace:
                trace_turn = {
                    "turn": turns, "input": p_tok, "cached": c_tok, "output": o_tok,
                    "finish_reason": choice.get("finish_reason"),
                    "tools": [],
                }
                turn_trace.append(trace_turn)
            if truncated_response(choice, o_tok):
                # Never execute or replay a partial write. Count the request
                # and usage, but keep invalid tool JSON out of future prompts.
                truncations += 1
                previous_action, streak = None, 0
                if trace:
                    trace_turn["truncated"] = True
                    trace_turn["tools"] = [
                        {"name": (tc.get("function") or {}).get("name"), "executed": False,
                         "outcome": "rejected"}
                        for tc in tool_calls if isinstance(tc, dict)
                    ]
                if truncations >= MAX_CONSECUTIVE_TRUNCATIONS:
                    status = "OutputLimit"
                    summary = f"E:OUTPUT_LIMIT {truncations} consecutive truncated replies"
                    break
                messages.append({"role": "user", "content": (
                    f"E:OUTPUT_LIMIT Reply exceeded {MAX_OUTPUT_TOKENS} tokens. No action ran. "
                    + ("Send one short tool call. For large files use run_shell for a small targeted "
                       "edit instead of rewriting the file. Use read_file for complete reads."
                       if tools is BASELINE_TOOLS else
                       "Send a single short call. Prefer a small targeted edit.")
                )})
                continue
            truncations = 0
            messages.append(msg)
            if not tool_calls:
                messages.append({"role": "user", "content": "Call one tool, or done if complete."})
            for i, tc in enumerate(tool_calls):
                fn_name = tc["function"]["name"]
                raw_args = tc["function"].get("arguments") or "{}"
                fn_args = None
                executed = False
                outcome = "rejected"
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
                        outcome = "ok"
                    else:
                        selected_action = (fn_name, json.dumps(fn_args, sort_keys=True))
                        streak = streak + 1 if selected_action == previous_action else 1
                        if streak >= repeat_limit:
                            status = "RepeatedAction"
                            outcome = "repeated"
                            summary = "{} stopped before consecutive occurrence {}".format(
                                REPEATED_ACTION, repeat_limit,
                            )
                            tool_out = summary
                        else:
                            executed = True
                            tool_out = execute_tool(ws, fn_name, fn_args)
                            outcome = "ok"
                            if trace and fn_name == "run_shell":
                                outcome = "ok" if tool_out.partition("\n")[0] == "exit=0" else "error"
                            elif trace and fn_name == "read_file":
                                # A returns plain text for both file data and a missing file.
                                # An error-looking file can itself contain the exact diagnostic.
                                path = fn_args.get("path", "")
                                if (tool_out == f"ERROR: file not found: {path}"
                                        and not os.path.isfile(safe_ws_path(ws, path))):
                                    outcome = "error"
                            elif trace and tool_out == f"ERROR: unknown tool {fn_name}":
                                outcome = "error"
                except (KeyError, OSError, TypeError, ValueError, subprocess.TimeoutExpired) as ex:
                    if executed:
                        outcome = "timeout" if isinstance(ex, subprocess.TimeoutExpired) else "error"
                    tool_out = "ERROR: %s" % ex
                if trace:
                    details = {
                        "name": fn_name, "executed": executed, "outcome": outcome,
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
        if owns_workspace:
            shutil.rmtree(ws, ignore_errors=True)


# ---------------------------------------------------------------------------
# Ferrite Daemon Runner & Timeline Usage Parser
# ---------------------------------------------------------------------------

def parse_ferrite_timeline_usage(timeline_text):
    requests = {}
    outputs = {}
    sub_requests = {}
    sub_outputs = {}
    for line in timeline_text.splitlines():
        # Explore sub-agent calls are billed too. They share the parent's turn counter.
        m_sreq = re.fullmatch(r"\[\d+\] ExploreLlmRequest parent_seq=(\d+) sub_turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m_sreq:
            key = (int(m_sreq[1]), int(m_sreq[2]))
            if key in sub_requests:
                raise ValueError("duplicate Ferrite ExploreLlmRequest")
            sub_requests[key] = (int(m_sreq[3]), int(m_sreq[4]))
            continue
        m_sresp = re.match(r"^\[\d+\] ExploreLlmResponse parent_seq=(\d+) sub_turn=(\d+) out=(\d+) text=", line)
        if m_sresp:
            key = (int(m_sresp[1]), int(m_sresp[2]))
            if key in sub_outputs:
                raise ValueError("duplicate Ferrite ExploreLlmResponse")
            sub_outputs[key] = int(m_sresp[3])
            continue
        m_req = re.fullmatch(r"\[\d+\] LlmRequest turn=(-?\d+) in=(\d+) cached=(\d+)", line)
        if m_req:
            turn, prompt, cached = map(int, m_req.groups())
            if turn in requests:
                raise ValueError("duplicate Ferrite LlmRequest")
            requests[turn] = (prompt, cached)
            continue
        m_resp = re.match(r"^\[\d+\] LlmResponse turn=(-?\d+) out=(\d+) text=", line)
        if m_resp:
            turn, output = map(int, m_resp.groups())
            if turn in outputs:
                raise ValueError("duplicate Ferrite LlmResponse")
            outputs[turn] = output
    if not requests or requests.keys() != outputs.keys():
        raise ValueError("missing Ferrite usage records")
    if sub_requests.keys() != sub_outputs.keys():
        raise ValueError("missing Ferrite explore usage records")
    total_turns = len(requests) + len(sub_requests)
    if min(requests) != 1 or max(requests) > total_turns or (not sub_requests and max(requests) != len(requests)):
        raise ValueError("Ferrite turn numbers must cover 1 through N")
    for turn, (prompt, cached) in requests.items():
        validate_usage(prompt, cached, outputs[turn])
    for key, (prompt, cached) in sub_requests.items():
        validate_usage(prompt, cached, sub_outputs[key])
    return (
        total_turns,
        sum(prompt for prompt, cached in requests.values()) + sum(p for p, c in sub_requests.values()),
        sum(cached for prompt, cached in requests.values()) + sum(c for p, c in sub_requests.values()),
        sum(outputs.values()) + sum(sub_outputs.values()),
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
                         trace=False, repeat_limit=DEFAULT_REPEAT_LIMIT, *, tool_mode="dsl",
                         sync_exec=False, background_after_secs=None, extra_args=()):
    if tool_mode not in ("native", "dsl"):
        raise ValueError("expected native or dsl")
    ferrited = os.path.join(bin_dir, "ferrited")
    ferctl = os.path.join(bin_dir, "ferctl")
    with tempfile.TemporaryDirectory(prefix="fe-p0-") as root:
        ws = sc.get("workspace", os.path.join(root, "ws"))
        data_dir = os.path.join(root, "data")
        sock = os.path.join(root, "f.sock")
        if "workspace" not in sc:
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
                    "--tool-mode", tool_mode,
                    *(["--sync-exec"] if sync_exec else []),
                    *(["--background-after-secs", str(background_after_secs)] if background_after_secs is not None else []),
                    "--repeat-limit", str(repeat_limit),
                    *extra_args,
                ],
                cwd=ws, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
            )
            try:
                wait_sock(sock, daemon)
                t0 = time.monotonic()
                completed = subprocess.run(
                    [ferctl, "--socket", sock, "run", "--wait", sc["goal"]],
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=630 if sc.get("command_audit") is not None else 600,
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
                if status == "Failed" and summary.startswith((REPEATED_ACTION, "E:NO_PROGRESS")):
                    status = "RepeatedAction"

                structured = trace == "actions"
                timeline = subprocess.check_output(
                    [ferctl, "--socket", sock, "timeline", task_id] + (["--json"] if structured else []),
                    stderr=subprocess.PIPE, timeout=10,
                ).decode("utf-8", "replace")
                if structured:
                    import p0_actions
                    actions = p0_actions.ferrite(json.loads(timeline), tool_mode, status)
                    turns = len(actions)
                    prompt, cached, output = (sum(t[k] for t in actions) for k in p0_actions.TOKENS)
                else:
                    turns, prompt, cached, output = parse_ferrite_timeline_usage(timeline)
                if turns != reported_turns:
                    raise ValueError("Ferrite turn count differs from usage records")
                measured = result(
                    turns, prompt, cached, output, cache_weight, elapsed,
                    status == "Completed" and bool(sc["verify"](ws, summary)),
                    status, summary,
                )
                if structured:
                    measured["actions"] = actions
                elif trace:
                    measured["timeline"] = timeline
                return measured
            finally:
                # Also stop any shell commands still running in the daemon's group.
                try:
                    os.killpg(daemon.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                daemon.wait(timeout=10)
                if sc.get("command_audit") is not None:
                    from p0_progress import collect_commands
                    collect_commands(os.path.join(data_dir, "t-1.commands.jsonl"), sc["command_audit"])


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


def summarize_suite(rows, suite, token_target, turn_target, scenarios=SCENARIOS):
    selected = [row for row in rows if row["suite"] == suite]
    expected = sum(sc["suite"] == suite for sc in scenarios)
    paired = [row for row in selected if all("error" not in row[arm] for arm in ("baseline", "ferrite"))]
    summary = {
        "tasks": len(selected),
        "expected_tasks": expected,
        "measured_pairs": len(paired),
        "baseline_complete": sum("error" not in row["baseline"] for row in selected) == expected,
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
    baseline = summary["baseline"]
    ferrite = summary["ferrite"]
    if paired:
        summary["input_token_reduction"] = 1 - ferrite["eff_input_tokens"] / baseline["eff_input_tokens"]
        summary["turn_reduction"] = 1 - ferrite["turns"] / baseline["turns"]
    if len(paired) == expected:
        summary["acceptance_met"] = (
            summary["input_token_reduction"] >= token_target
            and summary["turn_reduction"] >= turn_target
            and ferrite["passed"] >= baseline["passed"]
            and baseline["passed"] > 0
        )
    if suite == "holdout":
        # Keep the historical aggregate for comparison. A runaway failure in
        # both arms must not make an unsolved task look like a cost win.
        summary["aggregate_target_met"] = summary["acceptance_met"]
        if summary["acceptance_met"] is not None:
            summary["acceptance_met"] = summary["acceptance_met"] and ferrite["passed"] == expected
        successes = [row for row in paired if row["baseline"]["passed"] and row["ferrite"]["passed"]]
        matched = {"pairs": len(successes), "input_token_reduction": None, "turn_reduction": None}
        for arm in ("baseline", "ferrite"):
            matched[arm] = {k: sum(row[arm][k] for row in successes)
                            for k in ("turns", "eff_input_tokens", "output_tokens")}
        if successes:
            for metric, key in (("input_token_reduction", "eff_input_tokens"), ("turn_reduction", "turns")):
                matched[metric] = 1 - matched["ferrite"][key] / matched["baseline"][key]
        summary["both_passed"] = matched
    return summary


def write_report(args, rows):
    if args.suite == "holdout":
        suites = {"holdout": summarize_suite(rows, "holdout", 0.40, 0.30, HOLDOUT)}
    else:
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
    if args.suite == "holdout":
        report["fixture_commit"] = SOURCE_COMMIT
        report["public_tests"] = args.public_tests
        if args.generated_tests:
            report["generated_tests_sha256"] = args.generated_hash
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
    parser.add_argument("--suite", choices=["ops", "code", "all", "holdout"], default="all",
                        help="all runs the original ops and code suites; holdout is opt-in")
    parser.add_argument("--scenario", action="append", choices=[sc["id"] for sc in SCENARIOS + HOLDOUT])
    examples = parser.add_mutually_exclusive_group()
    examples.add_argument("--public-tests", action="store_true",
                          help="give both holdout arms identical public regression tests")
    examples.add_argument("--generated-tests", metavar="JSON",
                          help="reuse reviewed examples from independent_tests.py for both holdout arms")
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
    scenarios = HOLDOUT if args.suite == "holdout" else SCENARIOS
    if args.generated_tests:
        if args.suite != "holdout":
            parser.error("--generated-tests requires --suite holdout")
        from independent_tests import load_cases
        scenarios, args.generated_hash = load_cases(args.generated_tests)
    if args.public_tests:
        if args.suite != "holdout":
            parser.error("--public-tests requires --suite holdout")
        scenarios = [with_public_tests(task) for task in scenarios]
    selected = [
        sc for sc in scenarios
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
    for i, sc in enumerate(scenarios):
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
                if suite == "holdout":
                    print("  both passed={}/{} pairs".format(metrics["both_passed"]["pairs"],
                                                             metrics["measured_pairs"]))
                print("  effective input reduction={:.1%}, turn reduction={:.1%}, "
                      "baseline passes={}, Ferrite passes={}".format(
                    metrics["input_token_reduction"], metrics["turn_reduction"],
                    metrics["baseline"]["passed"], metrics["ferrite"]["passed"],
                ))
    print("Report written to {}".format(args.report))
    return int(any("error" in row[arm] for row in rows for arm in ("baseline", "ferrite")))


if __name__ == "__main__":
    sys.exit(main())
