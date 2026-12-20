"""Controller-only bindings for public development trials.

Issue before launching a fresh environment. The controller assigns a unique
run_id, retains the original ticket and issued record, and seals only the
result produced by that run's trusted evaluator. Never accept these records
from the task environment. Hashes catch mix-ups and subsequent modification.
They are not signatures and cannot authenticate an untrusted producer or
detect an already stale reward handed to seal. In particular, two identical
reward files have the same digest. Keep the trusted records outside the agent.
"""

import hashlib
from pathlib import Path
from tempfile import TemporaryDirectory

import p0_eval as ev
import p0_public


def issue(spec, ticket, env_id, grader_id, run_id):
    """Bind an existing dev job to opaque controller identifiers."""
    if spec.get("split") != "dev":
        raise ValueError("receipts require a public dev plan")
    if not all(isinstance(v, str) and v.strip() for v in (env_id, grader_id, run_id)):
        raise ValueError("missing environment, grader or run identifier")
    job = ticket.get("job")
    plan = ev.digest(spec)
    if (not isinstance(job, list) or len(job) != 3 or type(job[1]) is not int
            or tuple(job) not in ev.schedule(spec)
            or ticket.get("model") != spec["model"] or ticket.get("plan") != plan
            or ev.digest([spec["lock"], ticket["dataset"] + "/" + ticket["task_id"]]) != job[0]):
        raise ValueError("ticket does not match the scheduled trial")
    data = {"version": 1, "split": "dev", "plan": plan, "job": list(job),
            "ticket_sha256": ev.digest(ticket), "env_id": env_id, "grader_id": grader_id,
            "run_id": run_id}
    return {**data, "issue_sha256": ev.digest(data)}


def _seal(issued, ticket, attempt, result):
    data = dict(issued)
    fingerprint = data.pop("issue_sha256", None)
    if (data.get("split") != "dev" or data.get("version") != 1 or ev.digest(data) != fingerprint
            or data["ticket_sha256"] != ev.digest(ticket)
            or data["plan"] != attempt.get("plan") or data["job"] != attempt.get("job")
            or type(attempt["job"][1]) is not int or type(attempt.get("completed")) is not bool):
        raise ValueError("trial, ticket or attempt mismatch")
    if ticket["dataset"].startswith("swe-bench-"):
        p0_public.prediction(ticket, attempt)
    return {"version": 1, "issue_sha256": fingerprint, "attempt_sha256": ev.digest(attempt),
            "result_sha256": hashlib.sha256(result).hexdigest()}


def seal(issued, ticket, attempt, result_file):
    """After grading, bind the full attempt (including its patch) and exact result bytes."""
    return _seal(issued, ticket, attempt, Path(result_file).read_bytes())


def grade(spec, ticket, attempt, result_file, issued, sealed):
    """Validate against the retained issue and seal, then delegate scoring."""
    expected = issue(spec, ticket, issued.get("env_id"), issued.get("grader_id"), issued.get("run_id"))
    if ev.digest(expected) != ev.digest(issued):
        raise ValueError("issued trial mismatch")
    result = Path(result_file).read_bytes()
    if ev.digest(_seal(issued, ticket, attempt, result)) != ev.digest(sealed):
        raise ValueError("sealed attempt or evaluator result mismatch")
    # The grader takes a path. Hand it a private copy of exactly the bytes
    # verified above, even if the caller's result path changes meanwhile.
    with TemporaryDirectory(prefix="fe-grade-") as directory:
        snapshot = Path(directory, "result")
        snapshot.write_bytes(result)
        return p0_public.grade(spec, ticket, attempt, snapshot)
