#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
Ferrite Phase 6 Verification Suite:
1. PathGuard isolation blocks sensitive host reads (E:PATH_DENIED).
2. R3 high-risk approval lifecycle via `ferctl approve` (WaitingApproval -> Approved -> Completed).
3. Windows UIA semantic tree via `fe-uia` & `ferrited` `gui` primitive (2 actions, < 500 tokens/step).
4. Browser AX tree via `ferrited` `browse` primitive against live HTTP form page (3 form actions, < 500 tokens/step, persistent browser_state.json).
"""

from __future__ import print_function
import json
import os
import shutil
import subprocess
import threading
import time

try:
    from BaseHTTPServer import BaseHTTPRequestHandler, HTTPServer
except ImportError:
    from http.server import BaseHTTPRequestHandler, HTTPServer

ROOT_DIR = "/tmp/ferrite-phase6-verify"
REPO_ROOT = "/root/ferrite-dev"
FERRITED = os.path.join(REPO_ROOT, "target/debug/ferrited")
FERCTL = os.path.join(REPO_ROOT, "target/debug/ferctl")
FE_UIA = os.path.join(REPO_ROOT, "target/debug/fe-uia")


def reset_dir(path):
    if os.path.exists(path):
        shutil.rmtree(path)
    os.makedirs(path)


def wait_sock(sock, timeout=4.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(sock):
            return
        time.sleep(0.03)
    raise RuntimeError("socket did not appear: %s" % sock)


def start_daemon(sock, data_dir, script_path, log_path):
    lf = open(log_path, "w")
    p = subprocess.Popen(
        [
            FERRITED,
            "--socket", sock,
            "--data-dir", data_dir,
            "--llm", "mock",
            "--mock-script", script_path,
        ],
        stdout=lf,
        stderr=subprocess.STDOUT,
    )
    wait_sock(sock)
    return p, lf


def wait_status(sock, task_id, target_statuses, timeout=8.0):
    deadline = time.time() + timeout
    last = ""
    while time.time() < deadline:
        try:
            out = subprocess.check_output(
                [FERCTL, "--socket", sock, "status", task_id],
                stderr=subprocess.STDOUT,
            ).decode("utf-8", "replace")
            last = out.strip()
            for st in target_statuses:
                if ("status=" + st) in out:
                    return out
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.08)
    raise RuntimeError("timed out waiting for %s; last=%s" % (target_statuses, last))


class FormPageHandler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        return

    def do_GET(self):
        divs = "".join("<div>wrapper %d</div>" % i for i in range(60))
        html = (
            "<html><body>"
            + divs
            + '<form action="/submit">'
            + '<input type="text" name="Email" placeholder="Email" />'
            + '<select name="Env"><option>staging</option><option>production</option></select>'
            + '<button type="submit">Submit</button>'
            + "</form></body></html>"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(html)))
        self.end_headers()
        self.wfile.write(html)


def test_1_path_guard_and_r3_approval():
    print("[1/4] Testing PathGuard isolation + R3 IM/CLI approval resume...")
    cdir = os.path.join(ROOT_DIR, "case1")
    reset_dir(cdir)
    sock = os.path.join(cdir, "f.sock")
    data = os.path.join(cdir, "data")
    script = os.path.join(cdir, "mock.txt")
    approved_marker = os.path.join(cdir, "r3_approved.ok")

    with open(script, "w") as f:
        f.write(
            "exec R0 cat /etc/shadow\n"
            "exec R3 touch %s\n"
            "done r3 approved and executed cleanly\n" % approved_marker
        )

    p, lf = start_daemon(sock, data, script, os.path.join(cdir, "d.log"))
    try:
        subprocess.check_call([FERCTL, "--socket", sock, "run", "test path guard and r3 approval"])
        st = wait_status(sock, "t-1", ["WaitingApproval"])
        assert "WaitingApproval" in st
        assert not os.path.exists(approved_marker), "R3 ran before approval!"

        app_out = subprocess.check_output([
            FERCTL, "--socket", sock, "approve", "t-1", "2", "--approver", "telegram:admin",
        ]).decode("utf-8", "replace")
        assert "approved=true" in app_out

        st_done = wait_status(sock, "t-1", ["Completed"])
        assert "Completed" in st_done
        assert os.path.exists(approved_marker), "R3 did not run after approval!"

        tl = subprocess.check_output([FERCTL, "--socket", sock, "timeline", "t-1"]).decode("utf-8", "replace")
        assert "E:PATH_DENIED" in tl, tl
        assert "ApprovalState seq=2 approved=true approver=telegram:admin" in tl, tl
        print("  PathGuard (E:PATH_DENIED) & R3 Approval flow verified")
    finally:
        p.terminate()
        p.wait()
        lf.close()


def test_2_windows_uia_and_fe_uia():
    print("[2/4] Testing fe-uia CLI & ferrited `gui` primitive (2 actions, <500 tok/step)...")
    uia_out = subprocess.check_output([
        FE_UIA, "--type-text", "1=Admin", "--click", "2", "--dump",
    ]).decode("utf-8", "replace")
    assert "Administrator" in uia_out or "Admin" in uia_out
    assert u"确定" in uia_out
    assert len(uia_out) / 4 < 500

    cdir = os.path.join(ROOT_DIR, "case2")
    reset_dir(cdir)
    sock = os.path.join(cdir, "f.sock")
    data = os.path.join(cdir, "data")
    script = os.path.join(cdir, "mock.txt")
    with open(script, "w") as f:
        f.write(
            "gui @win215 dump\n"
            "gui @win215 type 1 val=Administrator\n"
            "gui @win215 click 2\n"
            "done completed 2 windows gui actions\n"
        )

    p, lf = start_daemon(sock, data, script, os.path.join(cdir, "d.log"))
    try:
        subprocess.check_call([FERCTL, "--socket", sock, "run", "--wait", "windows gui test"])
        tl = subprocess.check_output([FERCTL, "--socket", sock, "timeline", "t-1"]).decode("utf-8", "replace")
        assert u'ok typed [1] Edit "用户名" = "Administrator"' in tl, tl
        assert u'ok clicked [2] Button "确定"' in tl, tl
        for line in tl.splitlines():
            if "StepEnd" in line and "digest=" in line:
                digest = line.split("digest=", 1)[1]
                assert len(digest) / 4 < 500, "GUI step exceeded 500 tokens: %d" % (len(digest) // 4)
        print("  Windows UIA semantic tree (2 actions, <500 tokens/step) verified")
    finally:
        p.terminate()
        p.wait()
        lf.close()


def test_3_browser_form_3_actions():
    print("[3/4] Testing `browse` primitive against live HTTP form (3 actions, <500 tok/step)...")
    srv = HTTPServer(("127.0.0.1", 0), FormPageHandler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever)
    t.daemon = True
    t.start()

    cdir = os.path.join(ROOT_DIR, "case3")
    reset_dir(cdir)
    sock = os.path.join(cdir, "f.sock")
    data = os.path.join(cdir, "data")
    script = os.path.join(cdir, "mock.txt")
    with open(script, "w") as f:
        f.write(
            "browse open http://127.0.0.1:%d/login\n"
            "browse type 1 val=ops@ferrite.local\n"
            "browse select 2 val=production\n"
            "browse click 3\n"
            "done completed 3 browser form actions\n" % port
        )

    p, lf = start_daemon(sock, data, script, os.path.join(cdir, "d.log"))
    try:
        subprocess.check_call([FERCTL, "--socket", sock, "run", "--wait", "browser form test"])
        tl = subprocess.check_output([FERCTL, "--socket", sock, "timeline", "t-1"]).decode("utf-8", "replace")
        assert '[1] textbox "Email"' in tl, tl
        assert 'ok typed [1] "Email" = "ops@ferrite.local"' in tl, tl
        assert 'ok selected [2] "Env" = "production"' in tl, tl
        assert 'ok clicked [3] button "Submit"' in tl, tl
        for line in tl.splitlines():
            if "StepEnd" in line and "digest=" in line:
                digest = line.split("digest=", 1)[1]
                assert len(digest) / 4 < 500, "Browser step exceeded 500 tokens: %d" % (len(digest) // 4)

        with open(os.path.join(data, "browser_state.json"), "r") as bf:
            bstate = json.load(bf)
        assert bstate["form_values"]["Email"] == "ops@ferrite.local"
        assert bstate["form_values"]["Env"] == "production"
        assert len(bstate["submitted_forms"]) == 1
        print("  Browser AX tree (3 form actions, <500 tokens/step, persisted) verified")
    finally:
        p.terminate()
        p.wait()
        lf.close()
        srv.shutdown()


def main():
    reset_dir(ROOT_DIR)
    test_1_path_guard_and_r3_approval()
    test_2_windows_uia_and_fe_uia()
    test_3_browser_form_3_actions()
    shutil.rmtree(ROOT_DIR)
    print("[4/4] ALL PHASE 6 VERIFICATION GATES PASSED!")


if __name__ == "__main__":
    main()
