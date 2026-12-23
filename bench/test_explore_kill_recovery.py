"""Integration test: kill -9 mid-explore must not corrupt parent recovery."""
import http.server
import json
import os
import shutil
import signal
import socketserver
import subprocess
import tempfile
import threading
import time
import unittest


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


def _tool_response(call_id, name, args):
    return {
        "id": "chatcmpl-" + call_id,
        "object": "chat.completion",
        "created": 1,
        "model": "mock-model",
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": json.dumps(args),
                            },
                        }
                    ],
                },
                "finish_reason": "tool_calls",
            }
        ],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
        },
    }


def _find_bin(name):
    bin_dir = os.environ.get("FE_P0_BIN_DIR")
    if bin_dir:
        cand = os.path.join(bin_dir, name)
        if os.path.isfile(cand):
            return cand
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "debug", name)
    if os.path.isfile(cand):
        return cand
    return None


class ExploreKillRecoveryTest(unittest.TestCase):
    def setUp(self):
        self.ferrited = _find_bin("ferrited")
        self.ferctl = _find_bin("ferctl")
        if not self.ferrited or not self.ferctl:
            self.skipTest("ferrited/ferctl binary not found in target/debug or FE_P0_BIN_DIR")
        self.tmp = tempfile.mkdtemp(prefix="ferrite-explore-kill-")
        self.ws = os.path.join(self.tmp, "ws")
        self.data = os.path.join(self.tmp, "data")
        os.makedirs(self.ws)
        os.makedirs(self.data)
        with open(os.path.join(self.ws, "sample.py"), "w") as f:
            f.write("needle = 42\n")
        self.sock = os.path.join(self.tmp, "ferrite.sock")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _start_mock_llm(self):
        lock = threading.Lock()
        state = {"calls": 0}
        mid_explore = threading.Event()
        release_mid_explore = threading.Event()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                return

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                _ = self.rfile.read(length)
                with lock:
                    state["calls"] += 1
                    idx = state["calls"]

                if idx == 1:
                    # Parent turn 1 invokes explore.
                    payload = _tool_response(
                        "c1",
                        "explore",
                        {"goal": "find needle", "max_turns": 4},
                    )
                elif idx == 2:
                    # Explore sub-turn 1 runs a read-only find so ExploreLlmResponse
                    # and ExploreStep are flushed to WAL.
                    payload = _tool_response(
                        "c2",
                        "find",
                        {"pattern": "needle", "kind": "text"},
                    )
                elif idx == 3:
                    # Explore sub-turn 2 blocks so the test can SIGKILL mid-explore.
                    mid_explore.set()
                    release_mid_explore.wait(timeout=15)
                    payload = _tool_response(
                        "c3",
                        "done",
                        {"summary": "subagent done should not finish parent"},
                    )
                else:
                    # After restart, parent resumes cleanly and finishes.
                    payload = _tool_response(
                        "c4",
                        "done",
                        {"summary": "parent recovered cleanly"},
                    )

                body = json.dumps(payload).encode("utf-8")
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                except BrokenPipeError:
                    pass

        server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        return server, port, mid_explore, release_mid_explore

    def _start_daemon(self, port):
        if os.path.exists(self.sock):
            os.remove(self.sock)
        env = dict(os.environ)
        env["OPENAI_API_KEY"] = "dummy-test-key"
        proc = subprocess.Popen(
            [
                self.ferrited,
                "--socket",
                self.sock,
                "--data-dir",
                self.data,
                "--workspace",
                self.ws,
                "--llm",
                "openai",
                "--tool-mode",
                "native",
                "--base-url",
                "http://127.0.0.1:%d/v1" % port,
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.time() + 10.0
        while time.time() < deadline:
            if proc.poll() is not None:
                out, err = proc.communicate()
                raise RuntimeError("ferrited exited early: %s %s" % (out, err))
            rc = subprocess.call(
                [self.ferctl, "--socket", self.sock, "ping"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if rc == 0:
                return proc
            time.sleep(0.05)
        proc.kill()
        raise RuntimeError("ferrited failed to become ready")

    def test_kill9_mid_explore_recovers_without_polluting_parent(self):
        # ThreadingHTTPServer is Python 3.7+; fall back to SocketServer mix-in on 3.6.
        server, port, mid_explore, release_mid_explore = self._start_mock_llm()
        p1 = None
        p2 = None
        try:
            p1 = self._start_daemon(port)
            run_out = subprocess.check_output(
                [self.ferctl, "--socket", self.sock, "run", "test explore crash recovery"],
                universal_newlines=True,
            )
            self.assertIn("t-1", run_out)
            self.assertTrue(
                mid_explore.wait(timeout=10.0),
                "explore sub-turn 2 never started",
            )
            # Let WAL flush ExploreLlmResponse and ExploreStep from sub-turn 1.
            time.sleep(0.3)
            os.kill(p1.pid, signal.SIGKILL)
            p1.wait(timeout=5.0)
            p1 = None
            release_mid_explore.set()

            p2 = self._start_daemon(port)
            deadline = time.time() + 15.0
            status_out = ""
            while time.time() < deadline:
                status_out = subprocess.check_output(
                    [self.ferctl, "--socket", self.sock, "status", "t-1"],
                    universal_newlines=True,
                )
                if "Completed" in status_out or "Failed" in status_out or "Poisoned" in status_out:
                    break
                time.sleep(0.1)

            self.assertIn("Completed", status_out, status_out)
            self.assertIn("parent recovered cleanly", status_out, status_out)
            self.assertNotIn("subagent done", status_out, status_out)
            self.assertIn("turns=3", status_out, status_out)

            timeline_out = subprocess.check_output(
                [self.ferctl, "--socket", self.sock, "timeline", "t-1"],
                universal_newlines=True,
            )
            self.assertIn("ExploreLlmResponse", timeline_out, timeline_out)
            self.assertIn("E:INTERRUPTED", timeline_out, timeline_out)
            self.assertIn("TaskFinished", timeline_out, timeline_out)
        finally:
            release_mid_explore.set()
            for p in (p1, p2):
                if p is not None and p.poll() is None:
                    p.kill()
                    p.wait(timeout=5.0)
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
