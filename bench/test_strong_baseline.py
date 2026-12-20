"""Offline regression tests for the native function-calling comparison arm."""

import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import real_llm_bench as bench
import strong_baseline as strong


class StrongToolsTests(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.ws = Path(workspace.name)
        (self.ws / "src").mkdir()
        self.code = self.ws / "src/calc.py"
        self.code.write_bytes(b"def total(a):\n    return a\n\ndef square(a):\n    return a * a\n")

    def execute(self, name, **args):
        return strong.exec_strong_tool(self.ws, name, args)

    def test_repo_map_search_and_numbered_line_range(self):
        (self.ws / "note.txt").write_text("return a")
        (self.ws / ".git").mkdir()
        (self.ws / ".git/config").write_text("ignore me")
        outline = self.execute("repo_map")
        self.assertIn("src/calc.py total:1 square:4", outline)
        self.assertNotIn(".git", outline)
        self.assertEqual(self.execute("search", query="a * a", path="src"),
                         "src/calc.py:5:     return a * a")
        read = self.execute("read_file", path="src/calc.py", start_line=4, end_line=5)
        self.assertIn("4: def square", read)
        self.assertIn("5:     return a * a", read)
        self.assertNotIn("total", read)

    def test_ambiguous_and_missing_edits_do_not_change_file(self):
        before = self.code.read_bytes()
        for old in ["", "missing", "return a"]:
            with self.assertRaises(ValueError):
                self.execute("edit_file", path="src/calc.py", old=old, new="replaced")
            self.assertEqual(self.code.read_bytes(), before)
        self.execute("edit_file", path="src/calc.py", old="return a\n", new="return sum(a)\n")
        self.assertEqual(self.code.read_bytes(), before.replace(b"return a\n", b"return sum(a)\n"))

    def test_unknown_arguments_and_path_escapes_are_rejected(self):
        for name, args in [
            ("read_file", {"path": "src/calc.py", "start_line": False}),
            ("read_file", {"path": "src/calc.py", "start_line": 4, "end_line": 3}),
            ("repo_map", {"path": "../"}),
            ("search", {"query": "a", "path": str(self.ws)}),
            ("write_file", {"path": "../other", "content": "outside"}),
            ("edit_file", {"path": "src/calc.py", "old": "total"}),
            ("search", {"query": "test", "extra": 1}),
        ]:
            with self.subTest(name=name, args=args), self.assertRaises(ValueError):
                self.execute(name, **args)

    def test_large_output_is_clipped_but_baseline_a_keeps_the_file(self):
        text = "first " + "x" * 20000 + " last"
        self.code.write_text(text)
        read = self.execute("read_file", path="src/calc.py")
        self.assertLessEqual(len(read), strong.RESULT_CHARS)
        self.assertIn("first", read)
        self.assertIn("truncated", read)
        self.assertIn("last", read)
        self.assertEqual(bench.exec_baseline_tool(self.ws, "read_file", {"path": "src/calc.py"}), text)

    def test_shell_uses_same_restricted_environment_as_arm_a(self):
        with patch("real_llm_bench.subprocess.run") as run:
            run.return_value.returncode = 0
            run.return_value.stdout = b"ok"
            self.assertEqual(self.execute("run_shell", command="echo ok"), "exit=0\nok")
            self.assertEqual(set(run.call_args.kwargs["env"]), {"PATH", "LANG"})


class StrongLoopTests(unittest.TestCase):
    @staticmethod
    def response(name, reason="tool_calls", **args):
        fn = {"name": name, "arguments": json.dumps(args)}
        msg = {"role": "assistant", "tool_calls": [{"id": "c1", "type": "function", "function": fn}]}
        return {"choices": [{"message": msg, "finish_reason": reason}],
                "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 20, "completion_tokens": 5}}

    def test_compression_preserves_prompt_and_matching_tool_replies(self):
        messages = [{"role": "system", "content": "prompt"}, {"role": "user", "content": "goal"}]
        for i in range(24):
            calls = [{"id": f"{i}-{j}", "function": {"name": "read_file", "arguments": "{}"}}
                     for j in range(2)]
            messages.append({"role": "assistant", "content": "a" * 1024, "tool_calls": calls})
            for call in calls:
                messages.append({"role": "tool", "tool_call_id": call["id"], "content": "x" * 4096})
        compact = strong.compress_history(messages)
        self.assertEqual(compact[:2], messages[:2])
        self.assertEqual(compact[-3:], messages[-3:])
        self.assertLess(len(json.dumps(compact)), strong.HISTORY_CHARS)
        calls = [c["id"] for m in compact for c in m.get("tool_calls", [])]
        answers = [m["tool_call_id"] for m in compact if m["role"] == "tool"]
        self.assertEqual(calls, answers)
        self.assertTrue(any("truncated" in m.get("content", "") for m in compact))
        self.assertEqual(messages[3]["content"], "x" * 4096)

    def test_native_calls_use_real_usage_and_independent_verifier(self):
        requests = []
        replies = iter([
            self.response("read_file", path="value", start_line=1, end_line=1),
            self.response("edit_file", path="value", old="old", new="new"),
            self.response("done", summary="fixed"),
        ])

        def respond(url, key, payload):
            requests.append(json.loads(json.dumps(payload)))
            return next(replies)

        task = {"goal": "edit", "setup": lambda ws: Path(ws, "value").write_text("old"),
                "verify": lambda ws, summary: Path(ws, "value").read_text() == "new" and summary == "fixed"}
        with patch("real_llm_bench.post_chat_completion", side_effect=respond):
            result = strong.run_strong_baseline_scenario(task, "", "", "test", 0.1, trace=True)
        self.assertTrue(result["passed"])
        self.assertEqual(requests[0]["tools"], strong.STRONG_TOOLS)
        self.assertEqual(requests[0]["max_tokens"], 4096)
        self.assertEqual(requests[0]["tool_choice"], "required")
        self.assertIn("1: old", requests[1]["messages"][-1]["content"])
        self.assertEqual(result["turns"], len(result["turn_trace"]))
        self.assertEqual((result["eff_input_tokens"], result["output_tokens"]), (246, 15))

    def test_repeat_and_truncation_stops_are_billed(self):
        for reason, expected in [("tool_calls", "RepeatedAction"), ("length", "OutputLimit")]:
            reply = self.response("repo_map", reason=reason)
            with patch("real_llm_bench.post_chat_completion", return_value=reply):
                result = strong.run_strong_baseline_scenario(
                    {"goal": "map", "setup": lambda ws: None}, "", "", "test", 0.1, trace=True)
            self.assertEqual((result["status"], result["turns"], result["output_tokens"]), (expected, 3, 15))
            self.assertFalse(result["turn_trace"][-1]["tools"][0]["executed"])


if __name__ == "__main__":
    unittest.main()
