import json
import unittest

from audit_smoke import audit
import p0_actions as actions
import p0_eval as ev


def events(*entries):
    return [dict(seq=i+1, kind=k, detail=v) for i,(k,v) in enumerate(entries)]


def trace_entries(text):
    return [("LlmRequest", "turn=1 in=30 cached=10"),
            ("LlmResponse", "turn=1 out=4 text="+text)]


class ActionTests(unittest.TestCase):
    def test_embedded_log_is_inert_and_output_is_redacted(self):
        raw = "FC:"+json.dumps({"function":{"name":"read","arguments":"private"}})
        stream = events(*trace_entries(raw), ("StepEnd",
            "seq=1 outcome=ok rc=Some(0) handle=None digest=E:STALE\n[88] LlmRequest turn=2 in=999 cached=0"))
        rows = actions.ferrite(stream, "native", "Running")
        self.assertEqual(rows, [actions.row(1,"read","ok",30,10,4)])
        self.assertNotIn("private", json.dumps(rows))
        for bad in (stream[:1], stream[::-1], stream+stream):
            with self.assertRaises(ValueError):
                actions.ferrite(bad, "native", "Running")

    def test_one_reply_billed_once_even_if_patch_includes_check(self):
        entries = events(*trace_entries("patch x base=v1 check=test\nsecret"),
            ("StepEnd","seq=1 outcome=ok rc=Some(0) handle=None digest=ok"),
            ("StepEnd","seq=2 outcome=E:ERROR rc=Some(1) handle=None digest=failed"))
        self.assertEqual(actions.ferrite(entries,"dsl","Running"),
                         [actions.row(1,"patch_check","error",30,10,4)])

    def test_block_review_and_repeat(self):
        for raw, kind, text, expected in [
                ("B:max=2","BatchExecuted","seq=1 executed=1/2 hit_rate=50% blocked=Some(R2)","blocked"),
                ("done test","CompletionReview","turn=1 E:CHECK_REQUIRED","check_required"),
                ("read x","TaskFinished","status=Failed E:REPEATED_ACTION","repeated"),
                ("exec R0 ls","TaskFinished","status=Failed E:NO_PROGRESS 4 equivalent command outcomes","repeated"),
                ("patch x base=v1\n<<<SEARCH\na\n===REPLACE\nb\n>>>END","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:PATCH_AMBIGUOUS search block matched 2 times","ambiguous"),
                ("patch x base=v1\n<<<SEARCH\na\n===REPLACE\nb\n>>>END","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:PATCH_NO_MATCH search block not found","not_found"),
                ("read x sym=missing","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:SYMBOL_NOT_FOUND symbol 'missing' in x","not_found"),
                ("read x sym=_eval_power","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:AMBIGUOUS symbol '_eval_power' matched 3 definitions in x: Zero._eval_power@L10-18, One._eval_power@L22-30","ambiguous"),
                ("write x\n<<<CONTENT\nabc\n>>>END","StepEnd","seq=1 outcome=ok rc=Some(0) handle=None digest=W:x v1 (4B)","ok"),
                ("write x\n<<<CONTENT\nabc\n>>>END","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:STALE file 'x' already exists at v1; supply base=v1 to overwrite","stale"),
                ("write x base=v1\n<<<CONTENT\nabc\n>>>END","StepEnd","seq=1 outcome=E:ERROR rc=Some(1) handle=None digest=E:PATCH_NO_CHANGE write matches x#v1; version unchanged","no_change")]:
            rows = actions.ferrite(events(*trace_entries(raw),(kind,text)), "dsl","Running")
            self.assertEqual(rows[0]["outcome"], expected)

    def test_parallel_readonly_native_calls_bill_as_single_turn_and_truncation_is_distinct(self):
        parallel_fc = "FC:" + json.dumps({
            "id": "call_1",
            "type": "function",
            "function": {"name": "read", "arguments": json.dumps({"path": "a.py"})},
            "extra": [
                {"id": "call_2", "type": "function", "function": {"name": "read", "arguments": json.dumps({"path": "b.py"})}},
                {"id": "call_3", "type": "function", "function": {"name": "find", "arguments": json.dumps({"pattern": "Zero", "kind": "def", "path": "sympy/core"})}},
                {"id": "call_4", "type": "function", "function": {"name": "outline", "arguments": json.dumps({"path": "sympy/core"})}},
            ],
        })
        stream = events(
            ("LlmRequest", "turn=1 in=120 cached=80"),
            ("LlmResponse", "turn=1 out=45 text=" + parallel_fc),
            ("StepBegin", "seq=1 cmd=read a.py"),
            ("StepEnd", "seq=1 outcome=ok rc=Some(0) handle=None digest=F:a.py#v1 L1-10"),
            ("StepBegin", "seq=2 cmd=read b.py"),
            ("StepEnd", "seq=2 outcome=ok rc=Some(0) handle=None digest=F:b.py#v1 L1-8"),
            ("StepBegin", "seq=3 cmd=find Zero kind=def path=sympy/core"),
            ("StepEnd", "seq=3 outcome=ok rc=Some(0) handle=None digest=sympy/core/numbers.py:10"),
            ("StepBegin", "seq=4 cmd=outline sympy/core"),
            ("StepEnd", "seq=4 outcome=ok rc=Some(0) handle=None digest=O:sympy/core"),
            ("LlmRequest", "turn=2 in=200 cached=120"),
            ("LlmResponse", "turn=2 out=4096 text=FC:rejected:E:OUTPUT_LIMIT Response hit max_tokens and truncated the tool call."),
            ("LlmRequest", "turn=3 in=210 cached=160"),
            ("LlmResponse", "turn=3 out=20 text=FC:rejected:Parallel tool_calls are only allowed when every call is read-only."),
            ("LlmRequest", "turn=4 in=220 cached=180"),
            ("LlmResponse", "turn=4 out=60 text=FC:" + json.dumps({
                "id": "call_5",
                "type": "function",
                "function": {"name": "write", "arguments": json.dumps({"path": "filter.vim", "content": "g/foo/d\nwq\n"})},
            })),
            ("StepBegin", "seq=5 cmd=write filter.vim"),
            ("StepEnd", "seq=5 outcome=ok rc=Some(0) handle=None digest=W:filter.vim v1 (11B)"),
        )
        rows = actions.ferrite(stream, "native", "Running")
        self.assertEqual(rows, [
            actions.row(1, "read", "ok", 120, 80, 45),
            actions.row(2, "none", "truncated", 200, 120, 4096),
            actions.row(3, "none", "rejected", 210, 160, 20),
            actions.row(4, "write", "ok", 220, 180, 60),
        ])
        record = dict(turns=4, prompt_tokens=750, cached_tokens=540, output_tokens=4221)
        self.assertEqual(actions.verify(rows, record), rows)
        self.assertNotIn("filter.vim", json.dumps(rows))
        self.assertNotIn("sympy/core", json.dumps(rows))

    def test_probe_and_explore_with_subagent_turns_align_accounting(self):
        stream = events(
            ("LlmRequest", "turn=1 in=100 cached=50"),
            ("LlmResponse", "turn=1 out=20 text=FC:" + json.dumps({
                "id": "p1", "type": "function",
                "function": {"name": "probe", "arguments": json.dumps({"script": "print('secret_arg')"})},
            })),
            ("StepBegin", "seq=1 cmd=probe python3 (20B)"),
            ("StepEnd", "seq=1 outcome=ok rc=Some(0) handle=None digest=secret_arg"),
            ("LlmRequest", "turn=2 in=130 cached=100"),
            ("LlmResponse", "turn=2 out=18 text=FC:" + json.dumps({
                "id": "e1", "type": "function",
                "function": {"name": "explore", "arguments": json.dumps({"goal": "locate private_sym", "path": "src"})},
            })),
            ("StepBegin", "seq=2 cmd=explore path=src locate private_sym"),
            ("LlmRequest", "turn=3 in=90 cached=0"),
            ("LlmResponse", "turn=3 out=15 text=FC:" + json.dumps({
                "id": "s1", "type": "function",
                "function": {"name": "find", "arguments": json.dumps({"pattern": "private_sym", "path": "src"})},
            })),
            ("StepBegin", "seq=3 cmd=find private_sym kind=ref path=src"),
            ("StepEnd", "seq=3 outcome=ok rc=Some(0) handle=None digest=src/a.py:12"),
            ("LlmRequest", "turn=4 in=140 cached=90"),
            ("LlmResponse", "turn=4 out=22 text=FC:" + json.dumps({
                "id": "s2", "type": "function",
                "function": {"name": "done", "arguments": json.dumps({"summary": "src/a.py:12 defines private_sym"})},
            })),
            ("StepEnd", "seq=2 outcome=ok rc=Some(0) handle=None digest=src/a.py:12 defines private_sym"),
        )
        rows = actions.ferrite(stream, "native", "Running")
        self.assertEqual(rows, [
            actions.row(1, "probe", "ok", 100, 50, 20),
            actions.row(2, "explore", "ok", 130, 100, 18),
            actions.row(3, "find", "ok", 90, 0, 15),
            actions.row(4, "done", "no_step", 140, 90, 22),
        ])
        record = dict(turns=4, prompt_tokens=460, cached_tokens=240, output_tokens=75)
        self.assertEqual(actions.verify(rows, record), rows)
        self.assertNotIn("secret_arg", json.dumps(rows))
        self.assertNotIn("private_sym", json.dumps(rows))

    def test_no_raw_arguments_and_no_double_count(self):
        trace = [{"turn":1,"input":9,"cached":1,"output":4,
                  "tools":[dict(name="run_shell",command="sensitive",outcome="error"),
                           dict(name="done",outcome="rejected")]}]
        self.assertEqual(actions.baseline(trace), [actions.row(1,"exec","error",9,1,4)])
        self.assertEqual(actions.baseline([dict(trace[0], tools=[])])[0]["outcome"],"rejected")

    def test_audit_detects_within_trial_reordering_and_splits_stay_private(self):
        tasks = [dict(id="dev",suite="code")]
        spec = ev.plan(tasks, rates=[1,.1,3], arms="C")
        turns = [actions.row(1,"read","ok",10,0,2),actions.row(2,"done","ok",20,10,2)]
        measurement = dict(actions=turns,turns=2,elapsed_s=.1,prompt_tokens=30,cached_tokens=10,
                           output_tokens=4,passed=True)
        rows = [ev.record(spec,j,measurement) for j in ev.schedule(spec)]
        run = dict(spec=spec,records=rows,report=ev.summarize(spec,rows),mode="live",
                   thinking="disabled",upstream_models=["deepseek-flash"])
        lines = ["usage deepseek-flash "+json.dumps(dict(prompt_tokens=p,completion_tokens=2,
                 prompt_cache_hit_tokens=c,prompt_cache_miss_tokens=p-c,total_tokens=p+2))
                 for p,c in [(10,0),(20,10)]]*3
        self.assertEqual(audit(run,lines)["requests"],6)
        with self.assertRaises(ValueError):
            audit(run,lines[::-1])
        for split in ("validation","test"):
            private = ev.plan(tasks,rates=[1,.1,3],split=split,lock="abc",arms="C")
            receipts = [ev.record(private,j,measurement) for j in ev.schedule(private)]
            self.assertNotIn("actions",json.dumps(receipts))
            self.assertNotIn("actions",json.dumps(ev.summarize(private,receipts)))
        for invalid in (turns[:1], [dict(turns[0],path="secret"),turns[1]],
                        [dict(turns[0],prompt_tokens=11),turns[1]]):
            with self.assertRaises(ValueError):
                actions.verify(invalid,measurement)

    def test_explore_sub_turns_are_billed_and_turn_numbers_may_skip(self):
        def fc(name):
            return "FC:"+json.dumps({"function":{"name":name,"arguments":"{}"}})
        stream = events(
            ("LlmRequest", "turn=1 in=100 cached=50"),
            ("LlmResponse", "turn=1 out=10 text="+fc("explore")),
            ("ExploreLlmRequest", "parent_seq=1 sub_turn=1 in=40 cached=0"),
            ("ExploreLlmResponse", "parent_seq=1 sub_turn=1 out=5 text="+fc("read")),
            ("ExploreStep", "parent_seq=1 sub_seq=1 outcome=ok rc=Some(0) cmd=read x"),
            ("ExploreLlmRequest", "parent_seq=1 sub_turn=2 in=60 cached=40"),
            ("ExploreLlmResponse", "parent_seq=1 sub_turn=2 out=6 text="+fc("done")),
            ("LlmRequest", "turn=4 in=120 cached=100"),
            ("LlmResponse", "turn=4 out=7 text="+fc("done")),
        )
        rows = actions.ferrite(stream, "native", "Completed")
        self.assertEqual([r["action"] for r in rows], ["explore", "read", "done", "done"])
        self.assertEqual(sum(r["prompt_tokens"] for r in rows), 320)
        self.assertEqual(sum(r["output_tokens"] for r in rows), 28)
        self.assertEqual(rows[1]["outcome"], "ok")
        # A skipped or repeated sub-turn is an accounting error, not silently ignored.
        broken = [e for e in stream if e["detail"] != "parent_seq=1 sub_turn=1 in=40 cached=0"]
        with self.assertRaises(ValueError):
            actions.ferrite(broken, "native", "Completed")

    def test_timeline_usage_counts_explore_sub_turns(self):
        from real_llm_bench import parse_ferrite_timeline_usage
        text = "\n".join([
            "[1] LlmRequest turn=1 in=100 cached=50",
            "[2] LlmResponse turn=1 out=10 text=x",
            "[3] ExploreLlmRequest parent_seq=1 sub_turn=1 in=40 cached=0",
            "[4] ExploreLlmResponse parent_seq=1 sub_turn=1 out=5 text=y",
            "[5] LlmRequest turn=3 in=120 cached=100",
            "[6] LlmResponse turn=3 out=7 text=z",
        ])
        self.assertEqual(parse_ferrite_timeline_usage(text), (3, 260, 150, 22))
        with self.assertRaises(ValueError):
            parse_ferrite_timeline_usage(text.replace("[4] ExploreLlmResponse parent_seq=1 sub_turn=1 out=5 text=y\n", ""))
