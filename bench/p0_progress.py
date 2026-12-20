"""Read-only development observer. Checkpoints are never used as verifier input."""
import base64
import hashlib
import os
import stat
import threading
import time
from pathlib import Path


class Progress:
    def __init__(self, path, limit=1024*1024):
        self.path = Path(path)
        self.limit = limit
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._watch, daemon=True)
        self.start = time.monotonic()
        self.changes = 0
        self.first = self.last = self.data = None

    def read(self):
        try:
            fd = os.open(self.path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
            with os.fdopen(fd, "rb") as f:
                before = os.fstat(fd)
                if not stat.S_ISREG(before.st_mode) or before.st_size > self.limit:
                    return None
                data = f.read(self.limit+1)
                after = os.fstat(fd)
                if (len(data) == before.st_size == after.st_size
                        and before.st_mtime_ns == after.st_mtime_ns):
                    return data
        except OSError:
            return None

    def sample(self):
        data = self.read()
        if data and data != self.data:
            self.changes += 1
            self.data = data
            self.last = round(time.monotonic()-self.start, 3)
            if self.first is None:
                self.first = self.last
        return data

    def _watch(self):
        while not self.stop.wait(.25):
            self.sample()

    def finish(self):
        self.stop.set()
        self.thread.join()
        final = self.sample()
        snapshot = dict(first_s=self.first, last_s=self.last, changes=self.changes,
                        sha256=hashlib.sha256(self.data).hexdigest() if self.data else None,
                        saved=base64.b64encode(self.data).decode() if self.data else None)
        return (base64.b64encode(final).decode() if final is not None else None), snapshot

def collect_commands(path, rows):
    """Keep only validated diagnostics, even when a worker deadline interrupts a write."""
    import json
    import re

    def digest(value):
        return isinstance(value, str) and re.fullmatch("[a-f0-9]{64}", value)

    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        with os.fdopen(fd, "rb") as source:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                return
            raw = source.read(2 * 1024 * 1024)
    except OSError:
        return
    fields = {"kind", "command", "status", "rc", "ms", "changed", "before", "after", "result"}
    risks = {"R0", "R1", "R2", "R3"}
    policies = {"async_eligible", "sync_requested", "r2_foreground", "r2_supervised", "wal_failed", "approval_required", "recovery"}
    reasons = policies | {"pending_job", "path_guard", "repeat_limit", "prior_timeout", "grace_elapsed", "no_replay"}

    def valid_dispatch(row):
        if set(row) == fields:
            return True  # v1 logs and non-exec steps
        return (row.get("kind") == "exec"
                and set(row) == fields | {"declared", "classified", "effective", "policy", "reason", "grace_s"}
                and row["declared"] in (*risks, None) and row["classified"] in (*risks, None)
                and row["effective"] in tuple(risks) and row["policy"] in tuple(policies)
                and row["reason"] in tuple(reasons)
                and type(row["grace_s"]) is int and 0 <= row["grace_s"] < 2**64)

    for line in raw.splitlines()[:4096]:
        if len(line) > 1024:
            continue
        try:
            row = json.loads(line)
            if (isinstance(row, dict)
                    and valid_dispatch(row)
                    and row["kind"] in ("exec", "check", "batch", "verifier")
                    and row["status"] in ("spawned", "ok", "error", "timeout", "interrupted",
                                          "wal_failed", "uncertain", "background", "deferred", "denied", "approval_required", "repeated", "retry_skipped")
                    and digest(row["command"])
                    and all(row[k] == "" or digest(row[k]) for k in ("before", "after"))
                    and (row["result"] is None or digest(row["result"]))
                    and (row["rc"] is None or type(row["rc"]) is int)
                    and type(row["ms"]) is int and row["ms"] >= 0
                    and (row["changed"] is None or type(row["changed"]) is bool)):
                rows.append(row)
        except (ValueError, RecursionError):
            continue
