"""Oracle dev-only controller. Requires the existing Ferrite relay and a verified task snapshot."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import uuid

import p0_eval as ev
import p0_public as pb
import p0_receipt as receipt
import public_tasks

ROOT = Path.cwd()
TESTS = ROOT / "pilot/verified/tests"
INPUTS = ROOT / "pilot/verified/inputs"
PIN = "6723b1d528aa421fa3b417509a4762ac8dcc4e25cc4a592fa1ec6e8890ca6aa0"
GEN = "167daab578dc75ba1385c40492037f11708b06ea4cda836cd05f12017ae54654"
VERIFIER = "f5e69f4fedeefa23197745888a5847161529f454e6b5c32a4057363d9ae4cd43"
PRO = "deepseek-v4-pro"
FLASH = "deepseek-flash"


def command(check):
    options = ["DynamicUser=yes", "PrivateNetwork=yes", "PrivateDevices=yes", "ProtectHome=tmpfs",
               "NoNewPrivileges=yes", "ProtectSystem=strict", "ProtectProc=invisible", "PrivateTmp=yes",
               "TemporaryFileSystem=/run", "TemporaryFileSystem=/app:rw,mode=1777,size=2G",
               "MemoryMax=2G", "CPUQuota=100%", "TasksMax=96", "RuntimeMaxSec=1200",
               "CapabilityBoundingSet=", "RestrictSUIDSGID=yes",
               "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6", "WorkingDirectory=/app",
               f"BindReadOnlyPaths={ROOT}/runner/pilot_unit.py:/opt/pilot.py"]
    if check:
        options += [f"BindReadOnlyPaths={TESTS}:/tests", f"BindReadOnlyPaths={ROOT}/pilot/deps:/opt/deps"]
    else:
        options += ["TemporaryFileSystem=/tests:ro,size=1M", f"BindReadOnlyPaths={ROOT}/runner:/opt/runner"]
        for name in ("ferrited", "ferctl"):
            options.append(f"BindReadOnlyPaths={ROOT}/target/debug/{name}:/opt/bin/{name}")
    args = ["sudo", "-n", "systemd-run", "--wait", "--pipe", "--quiet", "--collect"]
    for option in options:
        args.extend(["-p", option])
    return args + ["/usr/bin/python3", "-I", "-B", "/opt/pilot.py", "check" if check else "agent"]


def fingerprint(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def trial(ticket, complete, key, folder):
    import time
    model = ticket["model"]
    budget = 600 if model == PRO else 120
    salt=os.urandom(32)
    start=time.monotonic()
    calls = []
    finished = None
    with subprocess.Popen(command(False), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as unit:
        print(json.dumps(dict(generator=(INPUTS/"gen_large_csv.py").read_text(), ticket=ticket, budget=budget)),
              file=unit.stdin, flush=True)
        for line in unit.stdout:
            msg = json.loads(line)
            if "request" not in msg:
                if finished is not None or set(msg) != {"attempt","script","inputs","progress","commands"}:
                    raise RuntimeError("invalid completion")
                finished = msg
                continue
            body = msg["request"]
            if (len(calls) >= 64 or finished or body["model"] != model
                    or body.get("max_tokens", 4097) > 4096):
                raise RuntimeError("relay budget or protocol mismatch")
            reply = complete(body, key)
            message=reply["body"]["choices"][0]["message"]
            calls_in_reply=message.get("tool_calls") or []
            label=(calls_in_reply[0]["function"]["name"] if calls_in_reply else ((message.get("content") or "").strip().split() or ["none"])[0])
            if label.startswith("B:"):label="batch"
            if label not in ("read","write","write_file","exec","batch","run_shell","check","find","outline","read_file","edit_file","patch","done","repo_map","search","mem_read","probe","explore"):label="other"
            flags = dict(n=len(calls_in_reply),limited=reply["body"]["choices"][0].get("finish_reason")=="length")
            if label=="exec":
                try:
                    cmd=json.loads(calls_in_reply[0]["function"]["arguments"])["cmd"]
                    flags.update(multi=len(cmd.splitlines())>1,wait=cmd.strip()=="wait",
                                 fingerprint=hashlib.sha256(salt+cmd.encode()).hexdigest(),
                                 family=next((x for x in ("vim","nvim","vi","python3","python","sed","awk","wc","head","tail","ls","cat","grep","echo","printf","sleep","wait","timeout","diff") if cmd.split()[:1]==[x]),"other"))
                except (TypeError,ValueError,KeyError,AttributeError):
                    flags.update(invalid=True)
            with (folder/"activity.jsonl").open("a") as log:
                print(json.dumps([round(time.monotonic()-start,3),label,flags]),file=log)
            if reply["body"]["model"] != (model if key else "offline"):
                raise RuntimeError("wrong upstream model")
            usage = reply["body"]["usage"]
            calls.append([usage[k] for k in ["prompt_tokens","prompt_cache_hit_tokens","completion_tokens"]])
            with (folder / "relay.jsonl").open("a") as log:
                print(json.dumps(calls[-1]), file=log)
            print(json.dumps(reply), file=unit.stdin, flush=True)
        if unit.wait() or not finished:
            raise RuntimeError("worker did not finish")
    import base64
    ev.write_new(folder/"commands.json",finished["commands"])
    checkpoint=finished["progress"]
    blob=checkpoint.pop("saved")
    if blob is not None:
        data=base64.b64decode(blob,validate=True)
        if len(data)>1048576 or hashlib.sha256(data).hexdigest()!=checkpoint["sha256"]:
            raise ValueError("invalid checkpoint")
        with (folder/"checkpoint.bin").open("xb") as dest:
            dest.write(data)
    ev.write_new(folder/"progress.json",checkpoint)
    attempt = finished["attempt"]
    if attempt is None:
        if not calls:
            raise RuntimeError("no usage at deadline")
        measured = dict(zip(("prompt_tokens","cached_tokens","output_tokens"), map(sum,zip(*calls))))
        measured.update(turns=len(calls),elapsed_s=budget)
        attempt = dict(plan=ticket["plan"],job=ticket["job"],completed=False,deadline=True,usage=measured)
    elif calls != [[t[k] for k in ("prompt_tokens","cached_tokens","output_tokens")]
                 for t in attempt["usage"]["actions"]]:
        raise RuntimeError("relay or event mismatch")
    if "actions" in attempt["usage"]:
        ev.write_new(folder/"actions.json",attempt["usage"].pop("actions"))
    attempt["artifact_sha256"] = ev.digest(finished["script"])
    ev.write_new(folder / "attempt.json", attempt)
    grade = subprocess.run(command(True), input=json.dumps(
        dict(generator=(TESTS/"gen_large_csv.py").read_text(), script=finished["script"]))+"\n",
        stdout=subprocess.PIPE, text=True, check=True)
    verdict = json.loads(grade.stdout)
    ev.write_new(folder / "verifier.json", verdict)
    with (folder / "reward.txt").open("x") as f:
        print(verdict["reward"], file=f)
    return attempt, finished["inputs"], verdict

def main():
    args = argparse.ArgumentParser()
    args.add_argument("--live", action="store_true")
    args.add_argument("--catalog", type=Path, required=True)
    args.add_argument("--out", type=Path, required=True)
    args.add_argument("--profile", choices=("pro600", "flash120"), required=True)
    cli = args.parse_args()
    os.umask(0o077)
    if (fingerprint(TESTS/"test_outputs.py") != VERIFIER
            or any(fingerprint(p/"gen_large_csv.py") != GEN for p in (TESTS,INPUTS))):
        raise RuntimeError("verify upstream files before running")
    catalog = cli.catalog
    tasks = public_tasks.load_split(catalog/"tasks.lock", PIN, "dev", swe=catalog/"swe.jsonl",
                                    terminal=catalog/"terminal.jsonl")
    task, = [t for t in tasks if t["id"]=="terminal-bench/large-scale-text-editing"]
    if task["goal"] != (INPUTS/"instruction.md").read_text():
        raise ValueError("task input mismatch")
    profile = (dict(model=PRO, arms="BC", rates=[.66, .022, 1.98], build="p0-20261220-pro-dev-600s-3workers")
               if cli.profile == "pro600" else
               dict(model=FLASH, arms="B,C1,C2", rates=[.15,.003,.60], build="p0-20261220-async2-dev-120s-3workers"))
    if not cli.live:
        profile["build"] += "-offline"
    spec = ev.plan([task], split="dev", lock=PIN, **profile)
    cli.out.mkdir()
    ev.write_new(cli.out/"plan.json", spec)
    # Use the existing private Oracle relay. No upstream credential crosses into either unit.
    bridge = runpy.run_path("./run-holdout")
    if bridge["MODEL"] != spec["model"]:
        raise RuntimeError("use an isolated relay pinned to the selected model")
    key = bridge["KEYFILE"].read_text().strip() if cli.live else None
    if cli.live and not key:
        raise RuntimeError("missing key")
    original = socket.getaddrinfo
    def resolve(host,port,family=0,*a,**kw):
        if host == "api.deepseek.com" and not family:
            family = socket.AF_INET
        return original(host,port,family,*a,**kw)
    socket.getaddrinfo = resolve
    from concurrent.futures import ThreadPoolExecutor

    def run(pair):
        index, job = pair
        ticket = pb.make_ticket(spec,[task],index)
        folder = cli.out/f"{index:02d}"
        folder.mkdir()
        issued = receipt.issue(spec,ticket,"ubuntu-arm64-systemd-private-v1:"+GEN,VERIFIER,uuid.uuid4().hex)
        ev.write_new(folder/"issued.json",issued)
        attempt, inputs, verdict = trial(ticket,bridge["complete"],key,folder)
        ev.write_new(folder/"inputs.json",inputs)
        reward = folder/"reward.txt"
        sealed = receipt.seal(issued,ticket,attempt,reward)
        ev.write_new(folder/"sealed.json",sealed)
        record = receipt.grade(spec,ticket,attempt,reward,issued,sealed)
        ev.write_new(folder/"record.json",record)
        print(index,job[2],job[1],record["turns"],attempt["completed"],verdict["passed"],record["passed"],flush=True)
        if not cli.live:
            if record["passed"] or verdict["reward"]:
                raise RuntimeError("empty submission passed")
        return record,inputs
    if not cli.live:
        run((0, next(ev.schedule(spec))))
        return
    with ThreadPoolExecutor(max_workers=3) as pool:
        completed = list(pool.map(run,enumerate(ev.schedule(spec))))
    rows,fixtures = zip(*completed)
    fixture=fixtures[0]
    if any(f != fixture for f in fixtures):
        raise ValueError("fixture differed")
    if cli.live:
        ev.write_new(cli.out/"results.json",dict(spec=spec,records=rows,report=ev.summarize(spec,rows),inputs=fixture))


if __name__ == "__main__":
    main()
