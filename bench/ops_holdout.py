"""Hidden-answer ops tasks for the M1 holdout. No public tests are given to the agent.

Every task generates its files deterministically and carries decoys that a
shallow reading (most requests, biggest number, text sort) would pick. An
answer passes only if it names every expected value and none of the decoys.
`reference` and `decoy` exist for offline self-checks of the grader itself.
"""

import json
import random
import re
from datetime import date, datetime, timedelta

from real_llm_cases import setup_files

SUFFIX = " Reply with only the answer values."


def rnd(tag):
    return random.Random(f"ferrite-ops-holdout:{tag}")


def tok(value):
    return r"(?<![\w.-])" + re.escape(value) + r"(?![\w-]|\.\d)"


def hit(summary, item):
    options = item if isinstance(item, tuple) else (item,)
    return any(re.search(tok(v), summary, re.IGNORECASE) for v in options)


def first(item):
    return item[0] if isinstance(item, tuple) else item


def make(name, goal, files, must, forbid, decoy=None):
    """Build a case. `decoy` is a plausible wrong answer used only by self-tests."""
    def verify(workspace, summary):
        s = summary or ""
        return all(hit(s, m) for m in must) and not any(hit(s, f) for f in forbid)

    return {
        "id": name, "suite": "ops_holdout", "goal": goal + SUFFIX,
        "setup": lambda workspace: setup_files(workspace, files),
        "verify": verify, "files": files,
        "reference": " ".join(first(m) for m in must),
        "decoy": decoy if decoy is not None else " ".join(forbid),
    }


def shuffled(r, lines):
    lines = list(lines)
    r.shuffle(lines)
    return lines


def stamp(base, seconds):
    return (base + timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%S")


def t01_server_errors():
    r = rnd("01")
    culprit, runner, busiest = "10.1.7.41", "10.1.3.88", "10.1.9.5"
    plan = {culprit: (41, 20), runner: (33, 30), busiest: (7, 400), "10.1.2.2": (3, 120), "10.1.4.9": (5, 90)}
    lines = []
    for ip, (bad, good) in plan.items():
        statuses = [r.choice((500, 502, 503)) for _ in range(bad)]
        statuses += [r.choice((200, 200, 204, 301, 404)) for _ in range(good)]
        for st in statuses:
            sec = r.randint(0, 3599)
            lines.append(f'{ip} - - [22/Dec/2026:10:{sec // 60:02d}:{sec % 60:02d} +0000] '
                         f'"GET /api/v{r.randint(1, 3)}/items HTTP/1.1" {st} {r.randint(200, 9000)}')
    return make("ops_h01_server_errors",
                "In logs/access.log, which client IP received the most 5xx responses?",
                {"logs/access.log": "\n".join(shuffled(r, lines)) + "\n"}, [culprit], [runner, busiest])


def t02_slow_endpoint():
    r = rnd("02")
    spec = {"/v1/search": [460, 500] * 30, "/v1/cart": [340, 360] * 30, "/v1/export": [2000] * 4,
            "/v1/ping": [120] * 80, "/v1/login": [200, 240] * 15}
    lines = [f"{stamp(datetime(2026, 12, 22, 9), i)} GET {path} {ms}"
             for i, (path, ms) in enumerate((p, m) for p, v in spec.items() for m in v)]
    return make("ops_h02_slow_endpoint",
                "latency.log has 'time METHOD path milliseconds'. Among endpoints with at least 20 "
                "requests, which has the highest mean latency?",
                {"latency.log": "\n".join(shuffled(r, lines)) + "\n"}, ["/v1/search"],
                ["/v1/export", "/v1/cart"])


def t03_error_minute():
    r = rnd("03")
    base = datetime(2026, 12, 22, 14, 0, 0)
    counts = {7: (30, 10), 21: (22, 200), 33: (9, 20), 48: (12, 15)}
    lines = []
    for minute, (errors, infos) in counts.items():
        for i in range(errors):
            lines.append(f"{stamp(base, minute * 60 + r.randint(0, 59))} ERROR upstream reset ({i})")
        for i in range(infos):
            lines.append(f"{stamp(base, minute * 60 + r.randint(0, 59))} INFO request ok ({i})")
    lines.sort()
    return make("ops_h03_error_minute",
                "In app.log, which minute (HH:MM) contains the most ERROR lines?",
                {"app.log": "\n".join(lines) + "\n"}, ["14:07"], ["14:21"])


def t04_config_precedence():
    files = {
        "README.md": "Load order, later wins: conf/defaults.ini, conf/site.ini, conf/local.ini.\n"
                     "conf/local.ini is loaded only when ENABLE_LOCAL=1 in run/app.env.\n",
        "conf/defaults.ini": "[limits]\nmax_conns = 100\ntimeout = 30\n",
        "conf/site.ini": "[limits]\nmax_conns = 250\n",
        "conf/local.ini": "[limits]\nmax_conns = 400\n; max_conns = 900\n",
        "run/app.env": "ENABLE_LOCAL=0\nREGION=eu\n",
    }
    return make("ops_h04_config_precedence",
                "What is the effective max_conns for this app?", files, ["250"], ["400", "900"])


def t05_cron_jobs():
    files = {
        "cron.d/backup": "30 3 * * * root /opt/jobs/backup-db.sh\n",
        "cron.d/logs": "*/30 3 * * * root /opt/jobs/rotate-logs.sh\n",
        "cron.d/report": "30 3 * * 1 root /opt/jobs/weekly-report.sh\n",
        "cron.d/billing": "30 3 1 * * root /opt/jobs/billing-close.sh\n",
        "cron.d/assets": "30 15 * * * root /opt/jobs/sync-assets.sh\n",
        "cron.d/hourly": "0 * * * * root /opt/jobs/hourly-metrics.sh\n",
    }
    return make("ops_h05_cron_jobs",
                "Which jobs in cron.d run at 03:30 every single day? Give the script names.", files,
                [("backup-db", "backup-db.sh"), ("rotate-logs", "rotate-logs.sh")],
                ["weekly-report", "billing-close", "sync-assets", "hourly-metrics"])


def t06_port_conflict():
    names = "abcdefghijklmn"
    files = {}
    for i, n in enumerate(names):
        port, bind = 7000 + i, "10.0.0.5"
        if n == "a":
            port, bind = 8443, "0.0.0.0"
        if n == "m":
            port, bind = 8443, "0.0.0.0"
        if n == "c":
            port, bind = 9000, "127.0.0.1"
        if n == "d":
            port, bind = 9000, "10.0.0.5"
        files[f"services/svc-{n}.conf"] = f"[listen]\nbind = {bind}\nport = {port}\n"
    return make("ops_h06_port_conflict",
                "Two services in services/ cannot start because they bind the same address and port. "
                "Which two?", files, ["svc-a", "svc-m"], ["svc-c", "svc-d"])


def t07_cert_expiry():
    rows = [("a.example.com", "2026-12-30"), ("b.example.com", "2027-01-21"), ("c.example.com", "2027-01-22"),
            ("d.example.com", "2026-12-10"), ("e.example.com", "2027-03-01"), ("f.example.com", "2028-01-01")]
    csv = "host,expires\n" + "\n".join(f"{h},{d}" for h, d in rows) + "\n"
    return make("ops_h07_cert_expiry",
                "Using today.txt as the current date, which certificates in certs.csv expire within the "
                "next 30 days (inclusive) and have not already expired?",
                {"certs.csv": csv, "today.txt": "2026-12-22\n"},
                ["a.example.com", "b.example.com"], ["c.example.com", "d.example.com", "e.example.com"])


def t08_disk_owner():
    r = rnd("08")
    rows = [("/data/big/dump.sql", "alice", 40_000_000_000)]
    rows += [(f"/data/etl/part-{i:03d}", "svc-etl", 3_000_000_000) for i in range(30)]
    rows += [(f"/data/ml/ckpt-{i:03d}", "carol", 2_000_000_000) for i in range(25)]
    rows += [(f"/home/bob/f{i}", "bob", r.randint(1000, 90_000)) for i in range(40)]
    body = "path,owner,bytes\n" + "\n".join(f"{p},{o},{b}" for p, o, b in shuffled(r, rows)) + "\n"
    return make("ops_h08_disk_owner",
                "In du.csv, which owner uses the most disk in total?", {"du.csv": body},
                ["svc-etl"], ["alice", "carol"])


def t09_missing_env():
    files = {
        "app/web.py": 'import os\nDB = os.environ["DB_URL"]\nTTL = os.environ.get("CACHE_TTL", "60")\n'
                      'KEY = os.environ["SECRET_KEY"]\nDSN = os.getenv("SENTRY_DSN")\n',
        "app/worker.py": 'import os\nQ = os.environ["QUEUE_URL"]\nDB = os.environ["DB_URL"]\n',
        "deploy.env": "DB_URL=postgres://db/app\nCACHE_TTL=120\n# SECRET_KEY=change-me\n",
    }
    return make("ops_h09_missing_env",
                "Which environment variables does the code require (no default) that deploy.env does "
                "not define?", files, ["SECRET_KEY", "QUEUE_URL"], ["SENTRY_DSN", "CACHE_TTL", "DB_URL"])


def t10_restart_loop():
    r = rnd("10")
    end = datetime(2026, 12, 22, 12, 0, 0)
    events = []
    for _ in range(40):
        events.append(("unit-a", end - timedelta(minutes=r.randint(70, 280))))
    for _ in range(2):
        events.append(("unit-a", end - timedelta(minutes=r.randint(1, 55))))
    for _ in range(12):
        events.append(("unit-b", end - timedelta(minutes=r.randint(1, 55))))
    for _ in range(5):
        events.append(("unit-c", end - timedelta(minutes=r.randint(1, 55))))
    events.sort(key=lambda e: e[1])
    lines = [f"{t.strftime('%b %d %H:%M:%S')} host systemd[1]: {u}.service: Scheduled restart job, "
             f"restart counter is at {i + 1}." for i, (u, t) in enumerate(events)]
    lines.append(f"{end.strftime('%b %d %H:%M:%S')} host systemd[1]: Reached target multi-user.target.")
    return make("ops_h10_restart_loop",
                "In journal.log, which unit restarted the most in the final 60 minutes of the log?",
                {"journal.log": "\n".join(lines) + "\n"}, ["unit-b"], ["unit-a"])


def t11_admin_no_mfa():
    users = [
        {"name": "ana", "role": "admin", "mfa": False, "disabled": False},
        {"name": "ben", "role": "admin", "mfa": True, "disabled": False},
        {"name": "cy", "role": "admin", "mfa": False, "disabled": True},
        {"name": "dee", "role": "user", "mfa": False, "disabled": False},
        {"name": "eli", "role": "admin", "mfa": False, "disabled": False},
        {"name": "fay", "role": "viewer", "mfa": False, "disabled": False},
    ]
    return make("ops_h11_admin_no_mfa",
                "In users.json, which active (not disabled) admin accounts have MFA turned off?",
                {"users.json": json.dumps(users, indent=1) + "\n"}, ["ana", "eli"], ["ben", "cy", "dee", "fay"])


def t12_old_openssl():
    versions = {"h01": "3.0.2", "h02": "3.0.10", "h03": "3.0.7", "h04": "1.1.1w", "h05": "3.0.8", "h06": "3.1.4"}
    rows = ["host,package,version"]
    for h, v in versions.items():
        rows += [f"{h},openssl,{v}", f"{h},curl,7.{int(h[1:]) + 60}.0", f"{h},bash,5.1"]
    return make("ops_h12_old_openssl",
                "In inventory.csv, which hosts run an openssl version older than 3.0.8?",
                {"inventory.csv": "\n".join(rows) + "\n"}, ["h01", "h03", "h04"], ["h02", "h05", "h06"])


def t13_heartbeat_gap():
    base = datetime(2026, 12, 22, 10, 0, 0)
    lines = []
    for i in range(0, 7200, 10):
        t = base + timedelta(seconds=i)
        if timedelta(seconds=2850) < t - base < timedelta(seconds=3110):
            continue
        if timedelta(seconds=730) < t - base < timedelta(seconds=780):
            continue
        lines.append(f"{t.strftime('%Y-%m-%d %H:%M:%S')} heartbeat ok")
    return make("ops_h13_heartbeat_gap",
                "heartbeat.log should have a line every 10 seconds. Give the time (HH:MM:SS) of the last "
                "heartbeat before the longest gap and the gap length in seconds.",
                {"heartbeat.log": "\n".join(lines) + "\n"}, ["10:47:30", "260"], ["10:12:10"])


def t14_rate_limit():
    rows = []
    minute = 1_766_400_000 // 60 * 60

    def burst(client, start, count):
        rows.extend((start + (i * 59) // max(count - 1, 1), client) for i in range(count))

    burst("c1", minute, 130)
    burst("c2", minute + 30, 60)
    burst("c2", minute + 60 + 5, 60)
    burst("c3", minute + 120, 101)
    burst("c4", minute + 180, 100)
    for i in range(60):
        rows.append((minute + i * 7, f"quiet-{i % 5}"))
    body = "ts,client\n" + "\n".join(f"{t},{c}" for t, c in sorted(rows)) + "\n"
    return make("ops_h14_rate_limit",
                "requests.csv has epoch seconds. Which clients sent more than 100 requests within a single "
                "calendar minute (ts // 60)?", {"requests.csv": body}, ["c1", "c3"], ["c2", "c4"])


def t15_dns_mismatch():
    r = rnd("15")
    names = [f"host{i:02d}" for i in range(20)]
    ips = {n: f"10.20.{i}.{r.randint(2, 200)}" for i, n in enumerate(names)}
    wrong = {"host03": "10.20.3.250", "host11": "10.20.11.251", "host17": "10.20.17.252"}
    zone = "\n".join(f"{n}.corp.example. IN A {wrong.get(n, ips[n])}" for n in names)
    zone += "\nhost99.corp.example. IN A 10.20.99.9\n"
    expected = "name,ip\n" + "\n".join(f"{n},{ips[n]}" for n in names) + "\n"
    return make("ops_h15_dns_mismatch",
                "Which host names have an A record in zone.txt that differs from expected.csv? Ignore "
                "names that are missing from either file.", {"zone.txt": zone, "expected.csv": expected},
                ["host03", "host11", "host17"], ["host99", "host04"])


def t16_mixed_units():
    body = "proc rss\nworker-a 900000K\nworker-b 1536M\nworker-c 1.8G\nworker-d 2048M\nworker-e 700M\n"
    return make("ops_h16_mixed_units",
                "mem.txt lists resident memory with mixed units (K, M, G are binary). Which process uses "
                "the most memory?", {"mem.txt": body}, ["worker-d"], ["worker-a", "worker-c"])


def t17_first_event():
    body = "\n".join([
        "ev-1 2026-12-22 09:15:00+08:00 deploy started",
        "ev-2 2026-12-22T02:10:00Z cache flushed",
        "ev-3 2026-12-21 21:50:00-05:00 db failover",
        "ev-4 2026-12-22 10:05:00+09:00 queue stalled",
        "ev-5 2026-12-22 00:30:00-02:00 disk warning",
    ]) + "\n"
    return make("ops_h17_first_event",
                "Which event in events.log happened first in absolute time (compare in UTC)?",
                {"events.log": body}, ["ev-4"], ["ev-3", "ev-5"])


def t18_world_writable():
    rows = [("0666", "/srv/a.conf"), ("0777", "/srv/run.sh"), ("0702", "/srv/x.dat"), ("0757", "/srv/y.dat"),
            ("0775", "/srv/ok1"), ("0664", "/srv/ok2"), ("0620", "/srv/ok3"), ("0644", "/srv/ok4")]
    return make("ops_h18_world_writable",
                "perms.txt lists 'octal-mode path'. Which paths are writable by 'other' (world-writable)?",
                {"perms.txt": "\n".join(f"{m} {p}" for m, p in rows) + "\n"},
                ["/srv/a.conf", "/srv/run.sh", "/srv/x.dat", "/srv/y.dat"], ["/srv/ok1", "/srv/ok2", "/srv/ok3"])


def t19_retry_storm():
    r = rnd("19")
    plan = {"req-7f3a": (11, 2), "req-1c9e": (4, 40), "req-b002": (6, 6), "req-d4d4": (2, 1)}
    lines = []
    for rid, (bad, good) in plan.items():
        lines += [f"rid={rid} status=503" for _ in range(bad)] + [f"rid={rid} status=200" for _ in range(good)]
    return make("ops_h19_retry_storm",
                "In client.log, which request id received the most 503 responses?",
                {"client.log": "\n".join(shuffled(r, lines)) + "\n"}, ["req-7f3a"], ["req-1c9e", "req-b002"])


def t20_backup_gaps():
    start = date(2026, 11, 1)
    missing = {date(2026, 11, 9), date(2026, 11, 23), date(2026, 12, 4)}
    empty = date(2026, 11, 15)
    rows = []
    for i in range(60):
        d = start + timedelta(days=i)
        if d in missing:
            continue
        rows.append(f"{0 if d == empty else 5_000_000 + i * 1000} db-{d:%Y%m%d}.tar.gz")
    must = [(f"{d:%Y-%m-%d}", f"{d:%Y%m%d}") for d in sorted(missing | {empty})]
    return make("ops_h20_backup_gaps",
                "backups.txt lists 'size_bytes filename' for daily backups from 2026-11-01 to 2026-12-30. "
                "Which dates have no backup file, or an empty (0 byte) one?",
                {"backups.txt": "\n".join(rows) + "\n"}, must, ["2026-11-10", "2026-12-05"])


BUILDERS = [t01_server_errors, t02_slow_endpoint, t03_error_minute, t04_config_precedence, t05_cron_jobs,
            t06_port_conflict, t07_cert_expiry, t08_disk_owner, t09_missing_env, t10_restart_loop,
            t11_admin_no_mfa, t12_old_openssl, t13_heartbeat_gap, t14_rate_limit, t15_dns_mismatch,
            t16_mixed_units, t17_first_event, t18_world_writable, t19_retry_storm, t20_backup_gaps]

OPS_HOLDOUT = [build() for build in BUILDERS]
