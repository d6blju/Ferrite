"""In-unit entry points for the isolated Terminal-Bench development pilot only."""
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import threading


def generate(script, which):
    subprocess.run([sys.executable, "-I", "-B", "-", which], input=script.encode(), check=True,
                   stdout=subprocess.DEVNULL, timeout=90)


def agent(payload):
    import p0_public
    from worker import Forward  # Oracle's private stdio inference bridge

    generate(payload.pop("generator"), "both")
    inputs = {}
    for name in ("input.csv", "expected.csv"):
        with open(name, "rb") as f:
            inputs[name] = hashlib.file_digest(f, "sha256").hexdigest()
    with http.server.HTTPServer(("127.0.0.1", 0), Forward) as bridge:
        threading.Thread(target=bridge.serve_forever, daemon=True).start()
        import signal
        class AgentDeadline(BaseException):
            pass

        def stop(*_):
            raise AgentDeadline()

        signal.signal(signal.SIGALRM, stop)
        from p0_progress import Progress
        commands=[]
        observer=Progress("apply_macros.vim")
        observer.thread.start()
        budget = payload["budget"]
        if budget not in (120, 600):
            raise ValueError("invalid pilot budget")
        signal.alarm(budget)
        try:
            attempt = p0_public.run_worker(payload["ticket"], "/app",
                f"http://127.0.0.1:{bridge.server_port}/v1", "/opt/bin",command_audit=commands)
        except AgentDeadline:
            attempt = None
        finally:
            signal.alarm(0)
        script,progress=observer.finish()
        bridge.shutdown()
    print(json.dumps(dict(attempt=attempt,script=script,inputs=inputs,progress=progress,commands=commands)),flush=True)


def check(payload):
    import pytest

    generate(payload.pop("generator"), "input")
    if payload["script"] is not None:
        Path("apply_macros.vim").write_bytes(base64.b64decode(payload["script"], validate=True))
    results = []

    class Counts:
        def pytest_runtest_logreport(self, report):
            if report.when == "call":
                results.append(report.outcome)
            elif report.failed:
                results.append("broken")

    # Retain counts only. Do not send verifier failures back into the agent.
    with open(os.devnull, "w") as null:
        saved = os.dup(1)
        os.dup2(null.fileno(), 1)
        rc = pytest.main(["-q", "-p", "no:cacheprovider", "/tests/test_outputs.py"], plugins=[Counts()])
        sys.stdout.flush()
        os.dup2(saved, 1)
        os.close(saved)
    if (rc not in (0, 1) or len(results) != 5 or set(results) - {"passed", "failed"}
            or (rc == 0) != (results.count("passed") == 5)):
        raise RuntimeError("incomplete upstream verifier")
    print(json.dumps(dict(tests=len(results), passed=results.count("passed"), reward=int(rc == 0))))


if __name__ == "__main__":
    if os.getuid() == 0 or set(os.listdir("/sys/class/net")) != {"lo"} or Path.cwd() != Path("/app"):
        raise RuntimeError("expected an isolated unit")
    data = json.loads(sys.stdin.readline())
    if sys.argv[1] == "check":
        sys.path.insert(0, "/opt/deps")
        check(data)
    else:
        if Path("/tests").exists() and list(Path("/tests").iterdir()):
            raise RuntimeError("tests exposed to agent")
        sys.path.insert(0, "/opt/runner")
        agent(data)
