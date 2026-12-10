#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""
Ferrite Phase 5 Verification Suite:
1. L2 fault recovery: ferrite-init RSS < 5MB, restarts killed ferrited in < 1s (3x),
   resumes task in < 3s with 0 duplicate LLM turns.
2. L3 fault recovery: kill -9 both ferrite-init and ferrited mid-task, restart on persistent
   data dir, task auto-resumes and completes in < 3s.
3. Host-side sparse virtual disk reclamation: 5 write/zero/compact cycles via `ferctl vm compact`,
   verifying actual disk usage returns to ~0 bloat and `host_metrics.jsonl` records metrics.
4. Image build script bash syntax validation (`bash -n`).
"""

from __future__ import print_function
import json
import os
import shutil
import subprocess
import time

ROOT_DIR = "/tmp/ferrite-phase5-verify"
REPO_ROOT = "/root/ferrite-dev"
FERRITE_INIT = os.path.join(REPO_ROOT, "target/debug/ferrite-init")
FERRITED = os.path.join(REPO_ROOT, "target/debug/ferrited")
FERCTL = os.path.join(REPO_ROOT, "target/debug/ferctl")


def reset_dir(path):
    if os.path.exists(path):
        shutil.rmtree(path)
    os.makedirs(path)


def read_init_status(status_path):
    with open(status_path, "r") as f:
        return json.load(f)


def wait_for_child(status_path, old_pid=None, timeout=3.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(status_path):
            try:
                st = read_init_status(status_path)
                cpid = st.get("child_pid")
                if cpid is not None and cpid != old_pid:
                    return cpid
            except Exception:
                pass
        time.sleep(0.03)
    raise RuntimeError("ferrite-init did not spawn new child within %.2fs" % timeout)


def wait_sock(sock, timeout=3.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(sock):
            return
        time.sleep(0.03)
    raise RuntimeError("socket did not appear: %s" % sock)


def wait_completed(sock, task_id, timeout=6.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            out = subprocess.check_output(
                [FERCTL, "--socket", sock, "status", task_id],
                stderr=subprocess.STDOUT,
            ).decode("utf-8", "replace")
            if "status=Completed" in out:
                return out
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.05)
    raise RuntimeError("task %s did not complete within %.2fs" % (task_id, timeout))


def test_1_l2_supervisor_recovery():
    print("[1/4] Testing L2 recovery (ferrite-init <1s restart x3, RSS <5MB, <3s resume)...")
    cdir = os.path.join(ROOT_DIR, "l2")
    reset_dir(cdir)
    sock = os.path.join(cdir, "ferrite.sock")
    data = os.path.join(cdir, "data")
    status_file = os.path.join(cdir, "init-status.json")
    stop_file = os.path.join(cdir, "stop.flag")
    script = os.path.join(cdir, "mock.txt")
    log_path = os.path.join(cdir, "init.log")

    with open(script, "w") as f:
        f.write(
            'exec R0 sh -c "sleep 0.5; echo step1"\n'
            'exec R0 sh -c "sleep 0.5; echo step2"\n'
            'exec R0 sh -c "sleep 0.5; echo step3"\n'
            'done l2_supervisor_ok\n'
        )

    lf = open(log_path, "w")
    init_proc = subprocess.Popen(
        [
            FERRITE_INIT,
            "--ferrited", FERRITED,
            "--restart-delay-ms", "150",
            "--status-file", status_file,
            "--stop-file", stop_file,
            "--",
            "--socket", sock,
            "--data-dir", data,
            "--llm", "mock",
            "--mock-script", script,
        ],
        stdout=lf,
        stderr=subprocess.STDOUT,
    )

    try:
        cpid = wait_for_child(status_file)
        wait_sock(sock)

        rss_str = subprocess.check_output(["ps", "-o", "rss=", "-p", str(init_proc.pid)]).decode("utf-8").strip()
        rss_kb = int(rss_str)
        assert rss_kb < 5120, "ferrite-init RSS too high: %d KB" % rss_kb
        print("  ferrite-init RSS: %d KB (< 5MB target)" % rss_kb)

        subprocess.check_call([FERCTL, "--socket", sock, "run", "l2 multi-kill test"])

        # Kill ferrited 3 times in a row while task steps execute.
        for k in range(1, 4):
            time.sleep(0.2)
            t0 = time.time()
            subprocess.check_call(["kill", "-9", str(cpid)])
            new_cpid = wait_for_child(status_file, old_pid=cpid, timeout=2.0)
            restart_dt = time.time() - t0
            assert restart_dt < 1.0, "kill #%d restart took %.3fs (>= 1.0s)" % (k, restart_dt)
            wait_sock(sock, timeout=2.0)
            print("  kill -9 #%d: pid %d -> %d restarted in %.3fs (< 1.0s)" % (k, cpid, new_cpid, restart_dt))
            cpid = new_cpid

        t_rec = time.time()
        wait_completed(sock, "t-1", timeout=5.0)
        rec_dt = time.time() - t_rec
        assert rec_dt < 3.0, "recovery completion took %.3fs" % rec_dt

        tl = subprocess.check_output([FERCTL, "--socket", sock, "timeline", "t-1"]).decode("utf-8", "replace")
        for tnum in (1, 2, 3):
            cnt = tl.count("LlmRequest turn=%d " % tnum)
            assert cnt == 1, "turn %d called %d times: %s" % (tnum, cnt, tl)
        print("  L2 task resumed & completed in %.3fs with 0 duplicate LLM turns" % rec_dt)

        # Clean shutdown via stop file.
        with open(stop_file, "w") as sf:
            sf.write("stop\n")
        init_proc.wait()
        assert init_proc.returncode == 0
    finally:
        if init_proc.poll() is None:
            init_proc.kill()
            init_proc.wait()
        lf.close()


def test_2_l3_full_reboot_recovery():
    print("[2/4] Testing L3 recovery (kill -9 init + ferrited -> persistent WAL resume <3s)...")
    cdir = os.path.join(ROOT_DIR, "l3")
    reset_dir(cdir)
    sock = os.path.join(cdir, "ferrite.sock")
    data = os.path.join(cdir, "data")
    status_file = os.path.join(cdir, "init-status.json")
    stop_file = os.path.join(cdir, "stop.flag")
    script = os.path.join(cdir, "mock.txt")

    with open(script, "w") as f:
        f.write('exec R0 sh -c "sleep 0.5; echo l3_ok"\ndone l3_reboot_recovered\n')

    lf1 = open(os.path.join(cdir, "init1.log"), "w")
    p1 = subprocess.Popen(
        [
            FERRITE_INIT,
            "--ferrited", FERRITED,
            "--restart-delay-ms", "150",
            "--status-file", status_file,
            "--stop-file", stop_file,
            "--",
            "--socket", sock,
            "--data-dir", data,
            "--llm", "mock",
            "--mock-script", script,
        ],
        stdout=lf1,
        stderr=subprocess.STDOUT,
    )
    cpid = wait_for_child(status_file)
    wait_sock(sock)
    subprocess.check_call([FERCTL, "--socket", sock, "run", "l3 reboot test"])
    time.sleep(0.2)

    # Simulate abrupt VM/host power loss by killing BOTH init and ferrited.
    subprocess.call(["kill", "-9", str(cpid)])
    subprocess.call(["kill", "-9", str(p1.pid)])
    p1.wait()
    lf1.close()

    # Boot back up on the same persistent data dir.
    t0 = time.time()
    lf2 = open(os.path.join(cdir, "init2.log"), "w")
    p2 = subprocess.Popen(
        [
            FERRITE_INIT,
            "--ferrited", FERRITED,
            "--restart-delay-ms", "150",
            "--status-file", status_file,
            "--stop-file", stop_file,
            "--",
            "--socket", sock,
            "--data-dir", data,
            "--llm", "mock",
            "--mock-script", script,
        ],
        stdout=lf2,
        stderr=subprocess.STDOUT,
    )
    try:
        _ = wait_for_child(status_file, old_pid=cpid, timeout=2.0)
        wait_sock(sock, timeout=2.0)
        wait_completed(sock, "t-1", timeout=4.0)
        dt = time.time() - t0
        assert dt < 3.0, "L3 resume took %.3fs (>= 3.0s)" % dt
        tl = subprocess.check_output([FERCTL, "--socket", sock, "timeline", "t-1"]).decode("utf-8", "replace")
        assert tl.count("LlmRequest turn=1 ") == 1
        print("  L3 full-restart recovery completed in %.3fs (< 3.0s)" % dt)

        with open(stop_file, "w") as sf:
            sf.write("stop\n")
        p2.wait()
    finally:
        if p2.poll() is None:
            p2.kill()
            p2.wait()
        lf2.close()


def test_3_sparse_disk_reclaim_5_cycles():
    print("[3/4] Testing host-side sparse disk reclaim (5 cycles, zero residual bloat)...")
    cdir = os.path.join(ROOT_DIR, "reclaim")
    reset_dir(cdir)
    img = os.path.join(cdir, "ferrite-data.img")
    metrics_dir = os.path.join(cdir, "metrics")

    # Initialize 64MB sparse image via `ferctl vm up --dry-run` / truncate
    subprocess.check_call(["truncate", "-s", "67108864", img])
    base_blocks = int(subprocess.check_output(["stat", "-c", "%b", img]).decode("utf-8").strip()) * 512

    for cycle in range(1, 6):
        # Allocate 8MB real blocks on host
        with open(img, "r+b") as f:
            f.seek(0)
            f.write(b"\x5A" * (8 * 1024 * 1024))
            f.flush()
            os.fsync(f.fileno())
        bloated_bytes = int(subprocess.check_output(["stat", "-c", "%b", img]).decode("utf-8").strip()) * 512
        assert bloated_bytes >= 4 * 1024 * 1024, "expected bloated disk usage"

        # Zero out freed space (simulating fstrim/deleted temp artifacts) and compact
        with open(img, "r+b") as f:
            f.seek(0)
            f.write(b"\x00" * (8 * 1024 * 1024))
            f.flush()
            os.fsync(f.fileno())

        out = subprocess.check_output([
            FERCTL, "vm", "compact", "--backend", "linux",
            "--data-disk", img, "--metrics-dir", metrics_dir,
        ]).decode("utf-8", "replace")
        reclaimed_bytes = int(subprocess.check_output(["stat", "-c", "%b", img]).decode("utf-8").strip()) * 512
        assert reclaimed_bytes <= base_blocks + 8192, "bloat remained after cycle %d: %d" % (cycle, reclaimed_bytes)
        print("  cycle %d: %s" % (cycle, out.strip()))

    status_out = subprocess.check_output([
        FERCTL, "vm", "status", "--data-disk", img, "--metrics-dir", metrics_dir,
    ]).decode("utf-8", "replace")
    assert "last_reclaim:" in status_out, status_out
    with open(os.path.join(metrics_dir, "host_metrics.jsonl"), "r") as mf:
        lines = [l for l in mf if l.strip()]
    assert len(lines) == 5, "expected 5 metric records, got %d" % len(lines)
    print("  sparse disk reclaim verified across 5 cycles (0 residual bloat)")


def test_4_image_scripts():
    print("[4/4] Validating Alpine image scripts & wslconfig template...")
    subprocess.check_call(["bash", "-n", os.path.join(REPO_ROOT, "image/build-alpine-rootfs.sh")])
    with open(os.path.join(REPO_ROOT, "image/wslconfig.template"), "r") as f:
        tpl = f.read()
    assert "autoMemoryReclaim=dropcache" in tpl
    assert "sparseVhd=true" in tpl
    print("  image/build-alpine-rootfs.sh syntax & templates ok")


def main():
    reset_dir(ROOT_DIR)
    test_1_l2_supervisor_recovery()
    test_2_l3_full_reboot_recovery()
    test_3_sparse_disk_reclaim_5_cycles()
    test_4_image_scripts()
    shutil.rmtree(ROOT_DIR)
    print("ALL PHASE 5 VERIFICATION GATES PASSED!")


if __name__ == "__main__":
    main()
