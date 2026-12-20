"""Offline checks for A/B outcome telemetry and unchanged usage accounting."""

import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import real_llm_bench as bench
from strong_baseline import run_strong_baseline_scenario


def reply(*calls, reason="tool_calls"):
    tools = [{"id": str(i), "function": {"name": name, "arguments": json.dumps(args)}}
             for i, (name, args) in enumerate(calls)]
    return {"choices": [{"finish_reason": reason, "message": {"role": "assistant", "tool_calls": tools}}],
            "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 20, "completion_tokens": 5}}


class OutcomeTests(unittest.TestCase):
    def scenario(self, runner, replies):
        task = {"goal": "inspect", "verify": lambda ws, summary: False,
                "setup": lambda ws: Path(ws, "data").write_text("ERROR: file not found: data")}
        with patch.object(bench, "post_chat_completion", side_effect=replies):
            result = runner(task, "", "", "test", 0.1, trace=True)
        self.assertEqual(result["turns"], len(replies))
        self.assertEqual(result["eff_input_tokens"], 82 * len(replies))
        self.assertEqual(result["output_tokens"], 5 * len(replies))
        self.assertFalse(result["passed"])
        self.assertNotIn("ERROR: file not found", json.dumps(result["turn_trace"]))
        return [tool["outcome"] for turn in result["turn_trace"] for tool in turn["tools"]]

    def test_reads_rejections_truncation_and_unverified_done(self):
        for runner in (bench.run_baseline_scenario, run_strong_baseline_scenario):
            read = ("read_file", {"path": "data"})
            done = ("done", {"summary": "ok"})
            replies = [reply(read, done), reply(("read_file", {"path": "missing"})),
                       reply(("read_file", [])), reply(done, reason="length"), reply(done)]
            self.assertEqual(self.scenario(runner, replies),
                             ["ok", "rejected", "error", "rejected", "rejected", "ok"])

    def test_shell_status_timeout_and_repeat(self):
        for runner in (bench.run_baseline_scenario, run_strong_baseline_scenario):
            shell = lambda cmd: reply(("run_shell", {"command": cmd}))
            outcomes = [subprocess.CompletedProcess([], 0, b"ERROR: text"),
                        subprocess.CompletedProcess([], 1, b"exit=0"),
                        subprocess.TimeoutExpired("stalled", 60),
                        subprocess.CompletedProcess([], 0, b"")]
            with patch.object(bench.subprocess, "run", side_effect=outcomes) as run:
                observed = self.scenario(runner, [shell(cmd) for cmd in ("a", "b", "c", "c", "c")])
            self.assertEqual(run.call_count, 4)
            self.assertEqual(observed, ["ok", "error", "timeout", "ok", "repeated"])

    def test_failed_exact_edit_is_an_error(self):
        self.assertEqual(self.scenario(run_strong_baseline_scenario, [
            reply(("edit_file", {"path": "data", "old": "absent", "new": "new"})),
            reply(("done", {"summary": "ok"})),
        ]), ["error", "ok"])
