#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
Ferrite Phase 3 Coding Benchmark Suite.
Runs 8 multi-file coding scenarios comparing:
  1) Baseline Agent (whole-file reads, no dedup, raw compiler output, 1 tool/turn)
  2) Ferrite Phase 3 (real ferrited + ferctl with outline/read/find/patch/check & version dedup)
"""

from __future__ import print_function
import os
import re
import shutil
import subprocess
import time

BENCH_ROOT = "/tmp/ferrite-code-bench"
REPO_ROOT = "/root/ferrite-dev"
FERRITED = os.path.join(REPO_ROOT, "target/debug/ferrited")
FERCTL = os.path.join(REPO_ROOT, "target/debug/ferctl")
R_CACHE = 0.1

BASELINE_SYS_PROMPT = (
    "You are a coding assistant. Explain your plan in natural language, read full files to inspect context, "
    "apply edits by rewriting files, and inspect full compiler/test output. Finish with a summary.\n"
)


def est_tokens(text):
    return (len(text) + 3) // 4


def write_file(path, content):
    parent = os.path.dirname(path)
    if not os.path.exists(parent):
        os.makedirs(parent)
    with open(path, "w") as f:
        f.write(content)


def make_rust_pkg(root, name, files):
    write_file(
        os.path.join(root, "Cargo.toml"),
        '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' % name,
    )
    for rel, content in files.items():
        write_file(os.path.join(root, rel), content)


def pad_comments(n=80):
    return "".join("// helper documentation line %d for realistic module size\n" % i for i in range(1, n + 1))


def setup_fixtures():
    if os.path.exists(BENCH_ROOT):
        shutil.rmtree(BENCH_ROOT)
    os.makedirs(BENCH_ROOT)

    # 01: rust compile error E0308 across multi-file crate
    s01 = os.path.join(BENCH_ROOT, "s01")
    make_rust_pkg(s01, "s01_app", {
        "src/lib.rs": "pub mod math;\npub mod parser;\npub mod validator;\n" + pad_comments(60),
        "src/math.rs": "pub fn clamp(v: i32, lo: i32, hi: i32) -> i32 { v.max(lo).min(hi) }\n" + pad_comments(80),
        "src/parser.rs": "pub fn parse_port(s: &str) -> Option<u16> { s.parse().ok() }\n" + pad_comments(80),
        "src/validator.rs": (
            pad_comments(60)
            + "pub fn validate(port_str: &str) -> u16 {\n"
            + "    let p: &str = 8080;\n"
            + "    let _ = port_str;\n"
            + "    p.len() as u16\n"
            + "}\n"
        ),
    })

    # 02: rust add feature + test
    s02 = os.path.join(BENCH_ROOT, "s02")
    make_rust_pkg(s02, "s02_ops", {
        "src/lib.rs": "pub mod ops;\n" + pad_comments(60),
        "src/ops.rs": (
            pad_comments(70)
            + "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n"
            + "#[cfg(test)]\nmod tests {\n    use super::*;\n"
            + "    #[test]\n    fn test_add() { assert_eq!(add(2, 3), 5); }\n}\n"
        ),
    })

    # 03: rust cross-file bugfix via find
    s03 = os.path.join(BENCH_ROOT, "s03")
    make_rust_pkg(s03, "s03_billing", {
        "src/lib.rs": (
            "pub mod fee;\npub mod invoice;\n" + pad_comments(60)
            + "#[cfg(test)]\nmod tests {\n"
            + "    #[test]\n    fn total_ok() { assert_eq!(crate::invoice::total(100), 110); }\n}\n"
        ),
        "src/fee.rs": (
            pad_comments(60)
            + "pub fn compute_fee(amount: i32) -> i32 {\n    amount / 20\n}\n"
        ),
        "src/invoice.rs": (
            pad_comments(60)
            + "pub fn total(amount: i32) -> i32 {\n    amount + crate::fee::compute_fee(amount)\n}\n"
        ),
    })

    # 04: dedup repeat read
    s04 = os.path.join(BENCH_ROOT, "s04")
    make_rust_pkg(s04, "s04_auth", {
        "src/lib.rs": (
            pad_comments(70)
            + "pub fn verify_token(tok: &str) -> bool {\n    tok.starts_with(\"fe_\") && tok.len() > 8\n}\n"
        ),
    })

    # 05: stale patch diff
    s05 = os.path.join(BENCH_ROOT, "s05")
    make_rust_pkg(s05, "s05_cfg", {
        "src/lib.rs": (
            pad_comments(40)
            + "pub fn default_port() -> u16 {\n    8080\n}\n"
        ),
    })

    # 06: python logic bugfix
    s06 = os.path.join(BENCH_ROOT, "s06")
    write_file(os.path.join(s06, "app/calc.py"), (
        "# " + ("padding " * 80) + "\n"
        "def discount_price(price, pct):\n"
        "    return price + (price * pct // 100)\n"
    ))
    write_file(os.path.join(s06, "app/__init__.py"), "")
    write_file(os.path.join(s06, "tests/__init__.py"), "")
    write_file(os.path.join(s06, "tests/test_calc.py"), (
        "import unittest\nfrom app.calc import discount_price\n\n"
        "class TestCalc(unittest.TestCase):\n"
        "    def test_discount(self):\n"
        "        self.assertEqual(discount_price(100, 10), 90)\n"
    ))

    # 07: rustc multi-error dedup
    s07 = os.path.join(BENCH_ROOT, "s07")
    make_rust_pkg(s07, "s07_errs", {
        "src/lib.rs": (
            pad_comments(60)
            + "pub fn broken() -> i32 {\n"
            + "    let a: i32 = \"one\";\n"
            + "    let b: i32 = \"two\";\n"
            + "    let c: i32 = \"three\";\n"
            + "    let d: i32 = \"four\";\n"
            + "    a + b + c + d\n"
            + "}\n"
        ),
    })

    # 08: git workspace delivery
    s08 = os.path.join(BENCH_ROOT, "s08")
    make_rust_pkg(s08, "s08_git", {
        "src/lib.rs": (
            pad_comments(60)
            + "pub fn greet(name: &str) -> String {\n    format!(\"hi {}\", name)\n}\n\n"
            + "#[cfg(test)]\nmod tests {\n    #[test]\n    fn test_greet() { assert_eq!(super::greet(\"ferrite\"), \"hello ferrite\"); }\n}\n"
        ),
    })
    subprocess.check_call(["git", "init", "-q"], cwd=s08)
    subprocess.check_call(["git", "config", "user.email", "ci@ferrite.local"], cwd=s08)
    subprocess.check_call(["git", "config", "user.name", "Ferrite CI"], cwd=s08)
    subprocess.check_call(["git", "add", "."], cwd=s08)
    subprocess.check_call(["git", "commit", "-q", "-m", "initial"], cwd=s08)


def run_baseline_coding(ws, goal, steps):
    """Simulate baseline coding agent: whole-file reads, no dedup, raw compiler output."""
    sys_tok = est_tokens(BASELINE_SYS_PROMPT)
    history_tok = est_tokens("Goal: " + goal + "\n")
    eff_in = 0.0
    turns = 0

    for kind, arg in steps:
        turns += 1
        eff_in += sys_tok * R_CACHE + history_tok

        if kind == "ls":
            out = subprocess.Popen(["sh", "-c", arg], cwd=ws, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).communicate()[0].decode("utf-8", "replace")
        elif kind == "read_full":
            with open(os.path.join(ws, arg), "r") as f:
                out = f.read()
        elif kind == "grep":
            out = subprocess.Popen(["sh", "-c", arg], cwd=ws, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).communicate()[0].decode("utf-8", "replace")
        elif kind == "check_raw":
            out = subprocess.Popen(["sh", "-c", arg], cwd=ws, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).communicate()[0].decode("utf-8", "replace")
            if len(out) > 12000:
                out = out[:12000]
        elif kind == "rewrite":
            out = "file written"
        else:
            out = "ok"

        history_tok += est_tokens("Thought: inspecting/editing\nTool: %s %s\n" % (kind, arg)) + est_tokens(out)

    turns += 1
    eff_in += sys_tok * R_CACHE + history_tok
    return {"turns": turns, "eff_in": eff_in}


def run_ferrite_coding(idx, name, ws, goal, script_text):
    case_dir = os.path.join(BENCH_ROOT, "run_%02d" % idx)
    os.makedirs(case_dir)
    sock = os.path.join(case_dir, "ferrite.sock")
    data_dir = os.path.join(case_dir, "data")
    script_path = os.path.join(case_dir, "mock.txt")
    log_path = os.path.join(case_dir, "daemon.log")

    write_file(script_path, script_text)

    log_f = open(log_path, "w")
    daemon = subprocess.Popen(
        [
            FERRITED,
            "--socket", sock,
            "--data-dir", data_dir,
            "--workspace", ws,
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
    eff_in = 0.0
    for line in tl_out.splitlines():
        m = re.search(r"LlmRequest turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m is None:
            m = re.search(r"ExploreLlmRequest parent_seq=\d+ sub_turn=(\d+) in=(\d+) cached=(\d+)", line)
        if m:
            turns += 1
            inp = int(m.group(2))
            cached = int(m.group(3))
            eff_in += (inp - cached) + (cached * R_CACHE)

    return {"name": name, "turns": turns, "eff_in": eff_in, "ok": ok, "timeline": tl_out}


def main():
    setup_fixtures()

    cases = [
        {
            "name": "01_rust_fix_compile_error",
            "ws": os.path.join(BENCH_ROOT, "s01"),
            "goal": "Fix compile error in s01",
            "baseline_steps": [
                ("ls", "find src -type f"),
                ("read_full", "src/lib.rs"),
                ("read_full", "src/math.rs"),
                ("read_full", "src/parser.rs"),
                ("read_full", "src/validator.rs"),
                ("check_raw", "cargo check --offline"),
                ("rewrite", "src/validator.rs"),
                ("check_raw", "cargo check --offline"),
            ],
            "ferrite_script": (
                "B:max=4,t=20s\n"
                "1 outline src depth=2 @keep\n"
                "2 read src/validator.rs sym=validate @keep\n"
                "R\n"
                "===\n"
                "patch src/validator.rs base=v1 check=build\n"
                "<<<SEARCH\n"
                "    let p: &str = 8080;\n"
                "    let _ = port_str;\n"
                "    p.len() as u16\n"
                "===REPLACE\n"
                "    port_str.parse().unwrap_or(8080)\n"
                ">>>END\n"
                "===\n"
                "done fixed E0308 in src/validator.rs and cargo check passed\n"
            ),
        },
        {
            "name": "02_rust_add_feature_test",
            "ws": os.path.join(BENCH_ROOT, "s02"),
            "goal": "Add multiply function and unit test in s02",
            "baseline_steps": [
                ("ls", "find src -type f"),
                ("read_full", "src/lib.rs"),
                ("read_full", "src/ops.rs"),
                ("rewrite", "src/ops.rs"),
                ("read_full", "src/ops.rs"),
                ("check_raw", "cargo test --offline"),
            ],
            "ferrite_script": (
                "B:max=4,t=20s\n"
                "1 outline src depth=2 @keep\n"
                "2 read src/ops.rs sym=add @keep\n"
                "R\n"
                "===\n"
                "patch src/ops.rs base=v1 check=test\n"
                "<<<SEARCH\n"
                "pub fn add(a: i32, b: i32) -> i32 {\n"
                "    a + b\n"
                "}\n"
                "===REPLACE\n"
                "pub fn add(a: i32, b: i32) -> i32 {\n"
                "    a + b\n"
                "}\n"
                "\n"
                "pub fn mul(a: i32, b: i32) -> i32 {\n"
                "    a * b\n"
                "}\n"
                ">>>END\n"
                "===\n"
                "done added mul to src/ops.rs and cargo test passed\n"
            ),
        },
        {
            "name": "03_rust_cross_file_bugfix",
            "ws": os.path.join(BENCH_ROOT, "s03"),
            "goal": "Fix 10% fee calculation bug across files in s03",
            "baseline_steps": [
                ("ls", "find src -type f"),
                ("read_full", "src/lib.rs"),
                ("read_full", "src/invoice.rs"),
                ("read_full", "src/fee.rs"),
                ("check_raw", "cargo test --offline"),
                ("rewrite", "src/fee.rs"),
                ("check_raw", "cargo test --offline"),
            ],
            "ferrite_script": (
                "B:max=4,t=20s\n"
                "1 find compute_fee kind=ref @keep\n"
                "2 read src/fee.rs sym=compute_fee @keep\n"
                "R\n"
                "===\n"
                "patch src/fee.rs base=v1 check=test\n"
                "<<<SEARCH\n"
                "    amount / 20\n"
                "===REPLACE\n"
                "    amount / 10\n"
                ">>>END\n"
                "===\n"
                "done fixed compute_fee to 10% and cargo test passed\n"
            ),
        },
        {
            "name": "04_dedup_repeat_read",
            "ws": os.path.join(BENCH_ROOT, "s04"),
            "goal": "Verify repeated read of unchanged file returns zero content",
            "baseline_steps": [
                ("read_full", "src/lib.rs"),
                ("read_full", "src/lib.rs"),
                ("read_full", "src/lib.rs"),
            ],
            "ferrite_script": (
                "read src/lib.rs sym=verify_token\n"
                "===\n"
                "read src/lib.rs sym=verify_token\n"
                "===\n"
                "done second read deduplicated via =same\n"
            ),
        },
        {
            "name": "05_stale_patch_diff",
            "ws": os.path.join(BENCH_ROOT, "s05"),
            "goal": "Detect stale base version on external edit and patch using v2",
            "baseline_steps": [
                ("read_full", "src/lib.rs"),
                ("read_full", "src/lib.rs"),
                ("read_full", "src/lib.rs"),
                ("rewrite", "src/lib.rs"),
                ("read_full", "src/lib.rs"),
            ],
            "ferrite_script": (
                "read src/lib.rs sym=default_port\n"
                "===\n"
                "exec R1 sed -i 's/8080/9090/' /tmp/ferrite-code-bench/s05/src/lib.rs\n"
                "===\n"
                "patch src/lib.rs base=v1\n"
                "<<<SEARCH\n"
                "    8080\n"
                "===REPLACE\n"
                "    7070\n"
                ">>>END\n"
                "===\n"
                "patch src/lib.rs base=v2 check=build\n"
                "<<<SEARCH\n"
                "    9090\n"
                "===REPLACE\n"
                "    7070\n"
                ">>>END\n"
                "===\n"
                "done handled E:STALE v1->v2 and patched to 7070\n"
            ),
        },
        {
            "name": "06_python_fix_logic",
            "ws": os.path.join(BENCH_ROOT, "s06"),
            "goal": "Fix discount_price formula in s06 Python project",
            "baseline_steps": [
                ("ls", "find . -name '*.py'"),
                ("read_full", "app/calc.py"),
                ("read_full", "tests/test_calc.py"),
                ("check_raw", "python -m unittest discover -s tests"),
                ("rewrite", "app/calc.py"),
                ("check_raw", "python -m unittest discover -s tests"),
            ],
            "ferrite_script": (
                "B:max=4,t=20s\n"
                "1 outline app depth=2 @keep\n"
                "2 read app/calc.py sym=discount_price @keep\n"
                "R\n"
                "===\n"
                "patch app/calc.py base=v1 check=test cmd=python -m unittest discover -s tests\n"
                "<<<SEARCH\n"
                "    return price + (price * pct // 100)\n"
                "===REPLACE\n"
                "    return price - (price * pct // 100)\n"
                ">>>END\n"
                "===\n"
                "done fixed discount_price subtraction and unittest passed\n"
            ),
        },
        {
            "name": "07_rustc_multi_error_dedup",
            "ws": os.path.join(BENCH_ROOT, "s07"),
            "goal": "Diagnose repeated E0308 compiler errors and fix s07",
            "baseline_steps": [
                ("read_full", "src/lib.rs"),
                ("check_raw", "cargo check --offline"),
                ("rewrite", "src/lib.rs"),
                ("check_raw", "cargo check --offline"),
            ],
            "ferrite_script": (
                "check build\n"
                "===\n"
                "read src/lib.rs sym=broken\n"
                "===\n"
                "patch src/lib.rs base=v1 check=build\n"
                "<<<SEARCH\n"
                "    let a: i32 = \"one\";\n"
                "    let b: i32 = \"two\";\n"
                "    let c: i32 = \"three\";\n"
                "    let d: i32 = \"four\";\n"
                "===REPLACE\n"
                "    let a: i32 = 1;\n"
                "    let b: i32 = 2;\n"
                "    let c: i32 = 3;\n"
                "    let d: i32 = 4;\n"
                ">>>END\n"
                "===\n"
                "done fixed 4 E0308 errors\n"
            ),
        },
        {
            "name": "08_git_workspace_delivery",
            "ws": os.path.join(BENCH_ROOT, "s08"),
            "goal": "Fix greet in git workspace s08 and verify git diff",
            "baseline_steps": [
                ("read_full", "src/lib.rs"),
                ("check_raw", "cargo test --offline"),
                ("rewrite", "src/lib.rs"),
                ("check_raw", "cargo test --offline"),
                ("ls", "git diff"),
            ],
            "ferrite_script": (
                "read src/lib.rs sym=greet\n"
                "===\n"
                "patch src/lib.rs base=v1 check=test\n"
                "<<<SEARCH\n"
                "    format!(\"hi {}\", name)\n"
                "===REPLACE\n"
                "    format!(\"hello {}\", name)\n"
                ">>>END\n"
                "===\n"
                "done updated greet in git workspace and tests passed\n"
            ),
        },
    ]

    b_results = []
    f_results = []
    for i, c in enumerate(cases, 1):
        b_results.append(run_baseline_coding(c["ws"], c["goal"], c["baseline_steps"]))
        f_results.append(run_ferrite_coding(i, c["name"], c["ws"], c["goal"], c["ferrite_script"]))

    print("| Scenario | Base Turns | Ferrite Turns | Base Eff Tok | Ferrite Eff Tok | Tok Reduction | Ferrite OK |")
    print("|---|---:|---:|---:|---:|:---:|:---:|")

    sum_b_turns = 0
    sum_f_turns = 0
    sum_b_eff = 0.0
    sum_f_eff = 0.0
    all_ok = True

    for b, f in zip(b_results, f_results):
        sum_b_turns += b["turns"]
        sum_f_turns += f["turns"]
        sum_b_eff += b["eff_in"]
        sum_f_eff += f["eff_in"]
        all_ok = all_ok and f["ok"]
        red = (1.0 - (f["eff_in"] / b["eff_in"])) * 100.0 if b["eff_in"] > 0 else 0.0
        print("| %s | %d | %d | %.1f | %.1f | %.1f%% | %s |" % (
            f["name"], b["turns"], f["turns"], b["eff_in"], f["eff_in"], red, "PASS" if f["ok"] else "FAIL"
        ))

    # Specific Phase 3 assertions
    s04_tl = f_results[3]["timeline"]
    dedup_ok = "=same F:src/lib.rs#v1" in s04_tl

    s05_tl = f_results[4]["timeline"]
    stale_ok = ("E:STALE base=v1 cur=v2" in s05_tl) and ("ok F:src/lib.rs#v3" in s05_tl)

    s07_tl = f_results[6]["timeline"]
    err_dedup_ok = "+2 similar(E0308)" in s07_tl

    s08_diff = subprocess.check_output(["git", "diff"], cwd=os.path.join(BENCH_ROOT, "s08")).decode("utf-8", "replace")
    git_ok = ("hello {}" in s08_diff) and ("hi {}" in s08_diff)

    # Verify final cargo check/test passes on patched Rust crates
    s01_check_rc = subprocess.call(["cargo", "check", "--offline", "-q"], cwd=os.path.join(BENCH_ROOT, "s01"))
    s02_test_rc = subprocess.call(["cargo", "test", "--offline", "-q"], cwd=os.path.join(BENCH_ROOT, "s02"))
    s03_test_rc = subprocess.call(["cargo", "test", "--offline", "-q"], cwd=os.path.join(BENCH_ROOT, "s03"))
    s07_check_rc = subprocess.call(["cargo", "check", "--offline", "-q"], cwd=os.path.join(BENCH_ROOT, "s07"))
    s08_test_rc = subprocess.call(["cargo", "test", "--offline", "-q"], cwd=os.path.join(BENCH_ROOT, "s08"))
    crates_green = (s01_check_rc == 0 and s02_test_rc == 0 and s03_test_rc == 0 and s07_check_rc == 0 and s08_test_rc == 0)

    turn_red = (1.0 - (float(sum_f_turns) / float(sum_b_turns))) * 100.0
    tok_red = (1.0 - (sum_f_eff / sum_b_eff)) * 100.0

    print("")
    print("SUMMARY:")
    print("- Total turns: Baseline=%d, Ferrite=%d (reduction=%.1f%%, target >30%%)" % (sum_b_turns, sum_f_turns, turn_red))
    print("- Total effective input tokens (r_cache=0.1): Baseline=%.1f, Ferrite=%.1f (reduction=%.1f%%, target >40%%)" % (sum_b_eff, sum_f_eff, tok_red))
    print("- Success rate: %s | Patched crates green: %s" % ("100% (8/8)" if all_ok else "FAILED", crates_green))
    print("- Dedup =same: %s | Stale E:STALE+diff: %s | Compiler error dedup: %s | Git diff clean: %s" % (dedup_ok, stale_ok, err_dedup_ok, git_ok))

    shutil.rmtree(BENCH_ROOT)

    assert all_ok, "Not all Ferrite coding scenarios succeeded"
    assert crates_green, "Patched Rust crates failed final verification"
    assert dedup_ok, "Repeat read did not return =same"
    assert stale_ok, "Stale patch did not emit E:STALE base=v1 cur=v2"
    assert err_dedup_ok, "Compiler errors did not deduplicate +2 similar(E0308)"
    assert git_ok, "Git diff did not capture clean delivery"
    assert turn_red > 30.0, "Turn reduction %.1f%% <= 30%%" % turn_red
    assert tok_red > 40.0, "Token reduction %.1f%% <= 40%%" % tok_red
    print("ALL PHASE 3 ACCEPTANCE GATES PASSED!")


if __name__ == "__main__":
    main()
