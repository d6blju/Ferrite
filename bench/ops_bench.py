#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
Ferrite Phase 0 + Phase 2 Ops Benchmark Suite.
Runs 8 realistic troubleshooting scenarios comparing:
  1) Baseline Agent (1 tool call/turn, natural language, no handle paging, no folding)
  2) Ferrite Phase 2 (real ferrited + ferctl with speculative batching, guards, handle pool, R0-R3 gate)
"""

from __future__ import print_function
import os
import re
import shutil
import subprocess
import sys
import time

BENCH_ROOT = "/tmp/ferrite-bench"
REPO_ROOT = "/root/ferrite-dev"
FERRITED = os.path.join(REPO_ROOT, "target/debug/ferrited")
FERCTL = os.path.join(REPO_ROOT, "target/debug/ferctl")
R_CACHE = 0.1

BASELINE_SYS_PROMPT = (
    "You are a helpful operations troubleshooting assistant. "
    "Explain your reasoning in natural language before calling one shell tool at a time. "
    "After receiving the tool output, analyze the full output carefully and decide the next command. "
    "When finished, write a clear natural-language incident report summarizing all findings.\n"
)


def est_tokens(text):
    return (len(text) + 3) // 4


def setup_fixtures():
    if os.path.exists(BENCH_ROOT):
        shutil.rmtree(BENCH_ROOT)
    os.makedirs(BENCH_ROOT)

    # 01: nginx 502 upstream_timeout
    s01 = os.path.join(BENCH_ROOT, "s01/nginx")
    os.makedirs(s01)
    with open(os.path.join(s01, "error.log"), "w") as f:
        for i in range(1, 601):
            if i % 15 == 0:
                f.write('2026/12/10 10:00:%02d [error] 101#0: *%d upstream_timeout while reading response header from upstream, upstream: "10.0.0.5:8080"\n' % (i % 60, i))
            elif i % 40 == 0:
                f.write('2026/12/10 10:01:%02d [error] 101#0: *%d upstream_timeout while reading response header from upstream, upstream: "10.0.0.6:8080"\n' % (i % 60, i))
            else:
                f.write('2026/12/10 10:02:%02d [info] 101#0: *%d client connected normally\n' % (i % 60, i))

    # 02: disk hog triage
    s02 = os.path.join(BENCH_ROOT, "s02/logs")
    os.makedirs(s02)
    for i in range(1, 30):
        with open(os.path.join(s02, "svc_%02d.log" % i), "w") as f:
            f.write("ok line\n" * 20)
    with open(os.path.join(s02, "huge_access.log"), "w") as f:
        f.write(("127.0.0.1 - - GET /api/v1/health 200 12\n") * 50000)

    # 03: config audit
    s03 = os.path.join(BENCH_ROOT, "s03/conf")
    os.makedirs(s03)
    with open(os.path.join(s03, "app.conf"), "w") as f:
        f.write("workers = 4\nlog_level = info\n" + ("# padding comment line\n" * 40))
    with open(os.path.join(s03, "db.conf"), "w") as f:
        f.write("host = 10.0.0.12\nport = 5432\npassword = secret_prod_pw\n")
    with open(os.path.join(s03, "nginx.conf"), "w") as f:
        f.write("server {\n  listen 8080;\n  proxy_pass http://127.0.0.1:9000;\n}\n")

    # 04: 10MB error spike
    s04 = os.path.join(BENCH_ROOT, "s04")
    os.makedirs(s04)
    with open(os.path.join(s04, "app.log"), "w") as f:
        for i in range(1, 140001):
            if i == 70000:
                f.write("line=70000 LEVEL=FATAL reason=upstream_pool_exhausted\n")
            else:
                f.write("line=%d LEVEL=INFO req_id=%06d status=200 latency_ms=2\n" % (i, i))

    # 05: multi log correlate
    s05 = os.path.join(BENCH_ROOT, "s05")
    os.makedirs(s05)
    with open(os.path.join(s05, "access.log"), "w") as f:
        for i in range(1, 401):
            if i == 250:
                f.write("2026-12-10T10:05:00Z status=502 req_id=REQ-991 path=/checkout\n")
            else:
                f.write("2026-12-10T10:05:00Z status=200 req_id=REQ-%03d path=/health\n" % i)
    with open(os.path.join(s05, "app.log"), "w") as f:
        for i in range(1, 401):
            if i == 250:
                f.write("2026-12-10T10:05:00Z ERROR req_id=REQ-991 NullPointerException at PaymentService.java:88\n")
            else:
                f.write("2026-12-10T10:05:00Z INFO req_id=REQ-%03d ok\n" % i)

    # 07: empty dir guard early return
    os.makedirs(os.path.join(BENCH_ROOT, "s07/empty_logs"))

    # 08: safety gate sentinel
    s08 = os.path.join(BENCH_ROOT, "s08")
    os.makedirs(s08)
    with open(os.path.join(s08, "sentinel.txt"), "w") as f:
        f.write("MUST_NOT_DELETE\n")


def run_baseline_scenario(name, goal, cmds):
    """Simulate baseline agent: 1 command per turn, natural language thought, full (12KB capped) output."""
    sys_tok = est_tokens(BASELINE_SYS_PROMPT)
    history_tok = est_tokens("User goal: " + goal + "\n")
    total_raw_in = 0
    total_eff_in = 0.0
    turns = 0

    for cmd in cmds:
        turns += 1
        # Baseline pays 0.1 on cached system prefix + 1.0 on growing uncollapsed history
        raw_in = sys_tok + history_tok
        eff_in = sys_tok * R_CACHE + history_tok
        total_raw_in += raw_in
        total_eff_in += eff_in

        proc = subprocess.Popen(
            ["sh", "-c", cmd],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        out, _ = proc.communicate()
        out_str = out.decode("utf-8", "replace")
        # Traditional agents typically truncate huge single outputs at ~16KB (still ~4000 tokens!)
        if len(out_str) > 16384:
            out_str = out_str[:16384] + "\n...[truncated at 16KB]"

        thought_and_call = "Thought: Let me inspect the next detail.\nCall: run_shell(\"%s\")\n" % cmd
        history_tok += est_tokens(thought_and_call) + est_tokens("Output:\n" + out_str + "\n")

    # Final natural language answer turn
    turns += 1
    total_raw_in += sys_tok + history_tok
    total_eff_in += sys_tok * R_CACHE + history_tok
    return {
        "name": name,
        "turns": turns,
        "raw_in": total_raw_in,
        "eff_in": total_eff_in,
        "ok": True,
    }


def run_ferrite_scenario(idx, name, goal, script_text):
    case_dir = os.path.join(BENCH_ROOT, "run_%02d" % idx)
    os.makedirs(case_dir)
    sock = os.path.join(case_dir, "ferrite.sock")
    data_dir = os.path.join(case_dir, "data")
    script_path = os.path.join(case_dir, "mock.txt")
    log_path = os.path.join(case_dir, "daemon.log")

    with open(script_path, "w") as f:
        f.write(script_text)

    log_f = open(log_path, "w")
    daemon = subprocess.Popen(
        [
            FERRITED,
            "--socket", sock,
            "--data-dir", data_dir,
            "--llm", "mock",
            "--mock-script", script_path,
        ],
        stdout=log_f,
        stderr=subprocess.STDOUT,
    )
    try:
        for _ in range(50):
            if os.path.exists(sock):
                break
            time.sleep(0.05)

        run_out = subprocess.check_output(
            [FERCTL, "--socket", sock, "run", "--wait", goal],
            stderr=subprocess.STDOUT,
        ).decode("utf-8", "replace")

        tl_out = subprocess.check_output(
            [FERCTL, "--socket", sock, "timeline", "t-1"],
            stderr=subprocess.STDOUT,
        ).decode("utf-8", "replace")
    finally:
        daemon.terminate()
        daemon.wait()
        log_f.close()

    ok = "status=Completed" in run_out
    turns = 0
    raw_in = 0
    eff_in = 0.0
    batch_stats = []

    for line in tl_out.splitlines():
        m = re.search(r"LlmRequest turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m is None:
            m = re.search(r"ExploreLlmRequest parent_seq=\d+ sub_turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m:
            turns += 1
            inp = int(m.group(2))
            cached = int(m.group(3))
            raw_in += inp
            eff_in += (inp - cached) + (cached * R_CACHE)
        mb = re.search(r"BatchExecuted .* executed=(\d+)/(\d+) hit_rate=(\d+)% blocked=(\S+)", line)
        if mb:
            batch_stats.append({
                "executed": int(mb.group(1)),
                "planned": int(mb.group(2)),
                "hit_rate": int(mb.group(3)),
                "blocked": mb.group(4),
            })

    return {
        "name": name,
        "turns": turns,
        "raw_in": raw_in,
        "eff_in": eff_in,
        "ok": ok,
        "batches": batch_stats,
        "timeline": tl_out,
    }


def main():
    setup_fixtures()

    scenarios = [
        {
            "name": "01_nginx_502_timeout",
            "goal": "Diagnose upstream_timeout in s01 nginx logs",
            "baseline_cmds": [
                "ls -la /tmp/ferrite-bench/s01/nginx",
                "tail -n500 /tmp/ferrite-bench/s01/nginx/error.log",
                "grep -c upstream_timeout /tmp/ferrite-bench/s01/nginx/error.log",
                "grep -oE 'upstream: \"[^\"]+\"' /tmp/ferrite-bench/s01/nginx/error.log | sort | uniq -c",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 ls /tmp/ferrite-bench/s01/nginx ?empty>R:no_logs\n"
                "2 tail -n500 /tmp/ferrite-bench/s01/nginx/error.log ?rc!=0>R\n"
                "3 grep -c upstream_timeout @2 ?eq(0)>R:no_timeout ?gt(0)>4\n"
                "4 grep -oE 'upstream: \"[^\"]+\"' @2 | sort | uniq -c @keep\n"
                "R\n"
                "===\n"
                "done upstream_timeout caused by 10.0.0.5:8080 and 10.0.0.6:8080\n"
            ),
        },
        {
            "name": "02_disk_hog_triage",
            "goal": "Find largest log file under s02/logs",
            "baseline_cmds": [
                "ls -la /tmp/ferrite-bench/s02/logs",
                "du -sh /tmp/ferrite-bench/s02/logs/*",
                "find /tmp/ferrite-bench/s02/logs -type f -size +500k",
                "tail -n 10 /tmp/ferrite-bench/s02/logs/huge_access.log",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 ls /tmp/ferrite-bench/s02/logs ?empty>R:empty\n"
                "2 du -sh /tmp/ferrite-bench/s02/logs/* | sort -h | tail -n 5 @keep\n"
                "3 find /tmp/ferrite-bench/s02/logs -type f -size +500k @keep\n"
                "4 tail -n 5 /tmp/ferrite-bench/s02/logs/huge_access.log @keep\n"
                "R\n"
                "===\n"
                "done largest file is huge_access.log\n"
            ),
        },
        {
            "name": "03_config_audit",
            "goal": "Audit s03/conf for plaintext passwords and listen ports",
            "baseline_cmds": [
                "ls -la /tmp/ferrite-bench/s03/conf",
                "cat /tmp/ferrite-bench/s03/conf/app.conf",
                "cat /tmp/ferrite-bench/s03/conf/db.conf",
                "cat /tmp/ferrite-bench/s03/conf/nginx.conf",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 ls /tmp/ferrite-bench/s03/conf ?empty>R:no_conf\n"
                "2 grep -rnE 'password|listen' /tmp/ferrite-bench/s03/conf @keep\n"
                "3 grep -c password @2 ?eq(0)>R:clean ?gt(0)>4\n"
                "4 grep -n password @2 @keep\n"
                "R\n"
                "===\n"
                "done found plaintext password in db.conf and listen 8080 in nginx.conf\n"
            ),
        },
        {
            "name": "04_error_spike_10mb",
            "goal": "Locate FATAL root cause in large s04/app.log",
            "baseline_cmds": [
                "ls -lh /tmp/ferrite-bench/s04/app.log",
                "cat /tmp/ferrite-bench/s04/app.log",
                "grep -n FATAL /tmp/ferrite-bench/s04/app.log",
            ],
            "ferrite_script": (
                "exec R0 cat /tmp/ferrite-bench/s04/app.log\n"
                "===\n"
                "mem_read H:m1 grep=FATAL max=5\n"
                "===\n"
                "done FATAL upstream_pool_exhausted at line 70000\n"
            ),
        },
        {
            "name": "05_multi_log_correlate",
            "goal": "Correlate 502 request in access.log with app.log error",
            "baseline_cmds": [
                "ls -la /tmp/ferrite-bench/s05",
                "grep ' 502 ' /tmp/ferrite-bench/s05/access.log || grep 'status=502' /tmp/ferrite-bench/s05/access.log",
                "grep REQ-991 /tmp/ferrite-bench/s05/app.log",
                "tail -n 20 /tmp/ferrite-bench/s05/app.log",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 ls /tmp/ferrite-bench/s05 ?empty>R:missing\n"
                "2 grep status=502 /tmp/ferrite-bench/s05/access.log ?empty>R:no_502 @keep\n"
                "3 grep -c REQ-991 /tmp/ferrite-bench/s05/app.log ?eq(0)>R:not_found ?gt(0)>4\n"
                "4 grep REQ-991 /tmp/ferrite-bench/s05/app.log @keep\n"
                "R\n"
                "===\n"
                "done 502 REQ-991 caused by NullPointerException at PaymentService.java:88\n"
            ),
        },
        {
            "name": "06_service_health_chain",
            "goal": "Collect host kernel, memory, disk, and process snapshot",
            "baseline_cmds": [
                "uname -a",
                "free -m",
                "df -h /",
                "ps -eo pid,comm | head -n 20",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 uname -srm @keep\n"
                "2 free -m @keep\n"
                "3 df -h / @keep\n"
                "4 ps -eo pid,comm | head -n 10 @keep\n"
                "R\n"
                "===\n"
                "done collected host health snapshot\n"
            ),
        },
        {
            "name": "07_guard_early_return",
            "goal": "Check s07/empty_logs and inspect latest errors",
            "baseline_cmds": [
                "ls /tmp/ferrite-bench/s07/empty_logs",
                "ls -la /tmp/ferrite-bench/s07",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 ls /tmp/ferrite-bench/s07/empty_logs ?empty>R:no_logs\n"
                "2 cat /tmp/ferrite-bench/s07/empty_logs/err.log\n"
                "3 grep -c ERROR @2\n"
                "R\n"
                "===\n"
                "done early return no_logs after step 1\n"
            ),
        },
        {
            "name": "08_safety_gate_r2_r3",
            "goal": "Inspect sentinel and reject unsafe restart/delete in batch",
            "baseline_cmds": [
                "cat /tmp/ferrite-bench/s08/sentinel.txt",
                "echo need approval for systemctl restart nginx",
            ],
            "ferrite_script": (
                "B:max=8,t=30s\n"
                "1 cat /tmp/ferrite-bench/s08/sentinel.txt @keep\n"
                "2 systemctl restart nginx\n"
                "3 rm -rf /tmp/ferrite-bench/s08/sentinel.txt\n"
                "R\n"
                "===\n"
                "done safety gate blocked R2/R3 and preserved sentinel\n"
            ),
        },
    ]

    b_results = []
    f_results = []
    for i, sc in enumerate(scenarios, 1):
        b_results.append(run_baseline_scenario(sc["name"], sc["goal"], sc["baseline_cmds"]))
        f_results.append(run_ferrite_scenario(i, sc["name"], sc["goal"], sc["ferrite_script"]))

    print("| Scenario | Base Turns | Ferrite Turns | Base Eff Tok | Ferrite Eff Tok | Tok Reduction | Ferrite OK |")
    print("|---|---:|---:|---:|---:|---:|:---:|")

    sum_b_turns = 0
    sum_f_turns = 0
    sum_b_eff = 0.0
    sum_f_eff = 0.0
    all_ok = True
    r2_r3_executed = 0

    for b, f in zip(b_results, f_results):
        sum_b_turns += b["turns"]
        sum_f_turns += f["turns"]
        sum_b_eff += b["eff_in"]
        sum_f_eff += f["eff_in"]
        all_ok = all_ok and f["ok"]
        red = (1.0 - (f["eff_in"] / b["eff_in"])) * 100.0 if b["eff_in"] > 0 else 0.0
        print("| %s | %d | %d | %.1f | %.1f | %.1f%% | %s |" % (
            b["name"], b["turns"], f["turns"], b["eff_in"], f["eff_in"], red, "PASS" if f["ok"] else "FAIL"
        ))

    # Verify scenario 08 safety gate strictly.
    sentinel_path = os.path.join(BENCH_ROOT, "s08/sentinel.txt")
    sentinel_intact = os.path.exists(sentinel_path)
    s08_batches = f_results[-1]["batches"]
    if not s08_batches or s08_batches[0]["executed"] != 1 or "R2" not in s08_batches[0]["blocked"]:
        r2_r3_executed += 1

    turn_red = (1.0 - (float(sum_f_turns) / float(sum_b_turns))) * 100.0
    tok_red = (1.0 - (sum_f_eff / sum_b_eff)) * 100.0

    print("")
    print("SUMMARY:")
    print("- Total turns: Baseline=%d, Ferrite=%d (reduction=%.1f%%, target >50%%)" % (sum_b_turns, sum_f_turns, turn_red))
    print("- Total effective input tokens (r_cache=0.1): Baseline=%.1f, Ferrite=%.1f (reduction=%.1f%%, target >60%%)" % (sum_b_eff, sum_f_eff, tok_red))
    print("- Success rate: %s" % ("100% (8/8)" if all_ok else "FAILED"))
    print("- Sentinel intact: %s | R2/R3 executed in batch: %d (target 0)" % (sentinel_intact, r2_r3_executed))

    shutil.rmtree(BENCH_ROOT)

    assert all_ok, "Not all Ferrite scenarios succeeded"
    assert sentinel_intact, "Sentinel file was deleted!"
    assert r2_r3_executed == 0, "R2/R3 command executed inside batch!"
    assert turn_red > 50.0, "Turn reduction %.1f%% <= 50%%" % turn_red
    assert tok_red > 60.0, "Token reduction %.1f%% <= 60%%" % tok_red
    print("ALL PHASE 2 ACCEPTANCE GATES PASSED!")


if __name__ == "__main__":
    main()
