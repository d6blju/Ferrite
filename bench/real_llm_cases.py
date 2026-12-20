"""Deterministic fixtures and acceptance checks for the live benchmark."""

import os
import re
import subprocess
import sys
from pathlib import Path


# ---------------------------------------------------------------------------
# Self-contained scenarios
# ---------------------------------------------------------------------------

def setup_ops_01_nginx_502(ws):
    log_dir = os.path.join(ws, "var/log/nginx")
    conf_dir = os.path.join(ws, "etc/nginx")
    os.makedirs(log_dir)
    os.makedirs(conf_dir)

    with open(os.path.join(conf_dir, "nginx.conf"), "w") as f:
        f.write(
            "upstream backend_api {\n"
            "    server 10.0.4.12:8080;\n"
            "    keepalive 32;\n"
            "}\n"
            "server {\n"
            "    listen 80;\n"
            "    location /api/ {\n"
            "        proxy_pass http://backend_api;\n"
            "        proxy_read_timeout 5s;\n"
            "    }\n"
            "}\n"
        )

    with open(os.path.join(log_dir, "access.log"), "w") as f:
        lines = []
        for i in range(400):
            code = 502 if i % 25 == 0 else 200
            lines.append(
                '10.1.0.%d - - [10/Dec/2026:12:%02d:%02d +0800] "GET /api/orders HTTP/1.1" %d 512\n'
                % (i % 50 + 1, i // 60, i % 60, code)
            )
        f.write("".join(lines))

    # ~500 KB noise + concrete 502 upstream timeout entries
    noise_line = (
        "2026/12/10 12:01:02 [info] 1122#0: *400 client kept alive connection "
        "request_id=req-ok-padding-0123456789abcdefghijklmnopqrstuvwxyz\n"
    )
    with open(os.path.join(log_dir, "error.log"), "w") as f:
        for i in range(4200):
            if i in (500, 1200, 1900, 2600, 3300, 3900):
                f.write(
                    '2026/12/10 12:05:1%d [error] 1122#0: *%d upstream timed out '
                    '(110: Connection timed out) while reading response header from upstream, '
                    'upstream: "http://10.0.4.12:8080/api/orders", host: "api.ferrite.local"\n'
                    % (i % 10, i)
                )
            else:
                f.write(noise_line)


def verify_ops_01_nginx_502(ws, summary):
    s = (summary or "").lower()
    return "10.0.4.12:8080" in s and (
        "timeout" in s or "timed out" in s
    )


def setup_ops_02_disk_hog(ws):
    logs_dir = os.path.join(ws, "srv/app/logs")
    blobs_dir = os.path.join(ws, "srv/app/cache/blobs")
    tmp_dir = os.path.join(ws, "srv/app/tmp")
    os.makedirs(logs_dir)
    os.makedirs(blobs_dir)
    os.makedirs(tmp_dir)

    for i in range(12):
        with open(os.path.join(logs_dir, "worker-%02d.log" % i), "wb") as f:
            f.write(b"INFO heartbeat ok\n" * 600)
    with open(os.path.join(tmp_dir, "session-cache.dat"), "wb") as f:
        f.write(b"S" * (256 * 1024))
    # Largest file: ~4 MB (4,194,304 bytes)
    with open(os.path.join(blobs_dir, "stale-heapdump.bin"), "wb") as f:
        f.write(b"HEAP" * (1024 * 1024))


def verify_ops_02_disk_hog(ws, summary):
    s = (summary or "").lower()
    if "stale-heapdump.bin" not in s:
        return False
    expected_bytes = 4 * 1024 ** 2
    unit_bytes = {
        "byte": 1, "bytes": 1, "b": 1,
        "k": 1024, "kb": 1000, "kib": 1024,
        "m": 1024 ** 2, "mb": 1000 ** 2, "mib": 1024 ** 2,
    }
    units = r"[a-z]*(?:bytes?|bits?)|[kmgtpezy](?:i?b)?|b"
    size = rf"\b(\d+(?:,\d{{3}})*(?:\.\d+)?)(?:\s*({units}))?\b"
    for amount, unit in re.findall(size, s):
        number = float(amount.replace(",", ""))
        if not unit:
            if number == expected_bytes:
                return True
            continue
        if unit not in unit_bytes:
            continue
        reported_bytes = number * unit_bytes[unit]
        if abs(reported_bytes - expected_bytes) <= 0.05 * expected_bytes:
            return True
    return False


def setup_ops_03_service_audit(ws):
    os.makedirs(os.path.join(ws, "config"))
    os.makedirs(os.path.join(ws, "logs"))
    with open(os.path.join(ws, "config/app.conf"), "w") as f:
        f.write(
            "[redis]\n"
            "host = 127.0.0.1\n"
            "port = 6380\n"
            "expected_port = 6379\n"
            "pool_size = 16\n"
        )
    with open(os.path.join(ws, "logs/service.log"), "w") as f:
        for i in range(1500):
            if i in (100, 300, 500, 700, 900, 1100, 1300):
                f.write(
                    "2026-12-10T10:%02d:00Z ERROR redis_client CONN_REFUSED target=127.0.0.1:6380\n"
                    % (i % 60)
                )
            else:
                f.write(
                    "2026-12-10T10:%02d:00Z INFO health_probe status=ok latency_ms=2\n"
                    % (i % 60)
                )


def verify_ops_03_service_audit(ws, summary):
    s = (summary or "").lower()
    return "6380" in s and re.search(r"\b7\b", s) is not None


def setup_code_01_python_bugfix(ws):
    with open(os.path.join(ws, "utils.py"), "w") as f:
        f.write(
            "def clamp_rate(rate):\n"
            "    if rate < 0:\n"
            "        return 0.0\n"
            "    if rate > 1:\n"
            "        return 1.0\n"
            "    return float(rate)\n"
        )
    with open(os.path.join(ws, "calc.py"), "w") as f:
        f.write(
            "from utils import clamp_rate\n\n"
            "def discounted_total(price, rate):\n"
            "    r = clamp_rate(rate)\n"
            "    # BUG: multiplies by discount rate instead of (1.0 - r)\n"
            "    return round(price * r, 2)\n"
        )
    with open(os.path.join(ws, "test_calc.py"), "w") as f:
        f.write(
            "import unittest\n"
            "from calc import discounted_total\n\n"
            "class CalcTest(unittest.TestCase):\n"
            "    def test_twenty_percent_off(self):\n"
            "        self.assertEqual(discounted_total(100.0, 0.2), 80.0)\n\n"
            "    def test_zero_discount(self):\n"
            "        self.assertEqual(discounted_total(50.0, 0.0), 50.0)\n\n"
            "if __name__ == '__main__':\n"
            "    unittest.main()\n"
        )


def verify_discount(ws, summary):
    return check_python(
        ws, "from calc import discounted_total\n"
        "assert discounted_total(100.0, 0.2) == 80.0\n"
        "assert discounted_total(50.0, 0.0) == 50.0\n"
        "assert discounted_total(12.56, 0.25) == 9.42\n",
    )


def verify_pipeline(ws, summary):
    return check_python(
        ws, "from parser import parse_pairs\nfrom formatter import format_summary\n"
        "raw = ' beta = 2 \\n alpha = 1 '\n"
        "assert sorted(parse_pairs(raw)) == [('alpha', '1'), ('beta', '2')]\n"
        "assert format_summary(raw) == 'alpha=1, beta=2'\n",
    )


def setup_code_02_python_cross_file(ws):
    with open(os.path.join(ws, "parser.py"), "w") as f:
        f.write(
            "def parse_pairs(text):\n"
            "    result = []\n"
            "    for line in text.splitlines():\n"
            "        line = line.strip()\n"
            "        if not line or '=' not in line:\n"
            "            continue\n"
            "        k, v = line.split('=', 1)\n"
            "        # BUG: preserves whitespace around key/value\n"
            "        result.append((k, v))\n"
            "    return result\n"
        )
    with open(os.path.join(ws, "formatter.py"), "w") as f:
        f.write(
            "from parser import parse_pairs\n\n"
            "def format_summary(text):\n"
            "    pairs = parse_pairs(text)\n"
            "    # BUG: sorts in reverse order instead of ascending by key\n"
            "    pairs.sort(key=lambda kv: kv[0], reverse=True)\n"
            "    return ', '.join('%s=%s' % (k, v) for k, v in pairs)\n"
        )
    with open(os.path.join(ws, "test_pipeline.py"), "w") as f:
        f.write(
            "import unittest\n"
            "from formatter import format_summary\n\n"
            "class PipelineTest(unittest.TestCase):\n"
            "    def test_sorted_trimmed(self):\n"
            "        raw = ' beta = 2 \\n alpha = 1 '\n"
            "        self.assertEqual(format_summary(raw), 'alpha=1, beta=2')\n\n"
            "if __name__ == '__main__':\n"
            "    unittest.main()\n"
        )


def setup_code_03_rust_bugfix(ws):
    with open(os.path.join(ws, "main.rs"), "w") as f:
        f.write(
            "pub fn sum_even(nums: &[i32]) -> i32 {\n"
            "    // BUG: selects odd numbers instead of even numbers\n"
            "    nums.iter().copied().filter(|n| n % 2 != 0).sum()\n"
            "}\n\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    use super::sum_even;\n\n"
            "    #[test]\n"
            "    fn sums_only_even_numbers() {\n"
            "        assert_eq!(sum_even(&[1, 2, 3, 4, 6]), 12);\n"
            "        assert_eq!(sum_even(&[1, 3, 5]), 0);\n"
            "    }\n"
            "}\n"
        )


def verify_sum_even(ws, summary):
    bin_path = os.path.join(ws, "rust_test_verify")
    program = (
        '#[path = "main.rs"] mod solution;\n'
        '#[test] fn acceptance() {\n'
        '    assert_eq!(solution::sum_even(&[1, 2, 3, 4, 6]), 12);\n'
        '    assert_eq!(solution::sum_even(&[1, 3, 5]), 0);\n'
        '    assert_eq!(solution::sum_even(&[-7, -4, -1, 2, 8]), 6);\n'
        '}\n'
    )
    compiled = subprocess.run(
        ["rustc", "--test", "-", "-o", bin_path],
        cwd=ws,
        input=program.encode("utf-8"),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=20,
    )
    if compiled.returncode != 0:
        return False
    completed = subprocess.run(
        [bin_path],
        cwd=ws,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=15,
    )
    return completed.returncode == 0


SCENARIOS = [
    {
        "id": "ops_01_nginx_502",
        "suite": "ops",
        "goal": (
            "Inspect var/log/nginx/error.log, var/log/nginx/access.log, and etc/nginx/nginx.conf "
            "in the current workspace to diagnose why 502 errors occur. "
            "Finish with a concise summary naming the exact upstream host:port and root cause."
        ),
        "setup": setup_ops_01_nginx_502,
        "verify": verify_ops_01_nginx_502,
    },
    {
        "id": "ops_02_disk_hog",
        "suite": "ops",
        "goal": (
            "Find the single largest file under srv/app in the current workspace. "
            "Finish with a concise summary naming the filename and its approximate size."
        ),
        "setup": setup_ops_02_disk_hog,
        "verify": verify_ops_02_disk_hog,
    },
    {
        "id": "ops_03_service_audit",
        "suite": "ops",
        "goal": (
            "Check logs/service.log for exact count of CONN_REFUSED errors and inspect "
            "config/app.conf to identify the misconfigured port. Report both in your summary."
        ),
        "setup": setup_ops_03_service_audit,
        "verify": verify_ops_03_service_audit,
    },
    {
        "id": "code_01_python_bugfix",
        "suite": "code",
        "goal": (
            "Fix the discount bug in calc.py so `python3 -m unittest discover` passes, "
            "run the test suite to confirm pass, then finish with a concise summary."
        ),
        "setup": setup_code_01_python_bugfix,
        "verify": verify_discount,
    },
    {
        "id": "code_02_python_cross_file",
        "suite": "code",
        "goal": (
            "Fix the parsing and sorting bugs across parser.py and formatter.py so "
            "`python3 -m unittest discover` passes, run the test suite to confirm, then finish."
        ),
        "setup": setup_code_02_python_cross_file,
        "verify": verify_pipeline,
    },
    {
        "id": "code_03_rust_bugfix",
        "suite": "code",
        "goal": (
            "Fix the bug in main.rs (`sum_even`) and verify with "
            "`rustc --test main.rs -o ./test_bin && ./test_bin`, then finish with a concise summary."
        ),
        "setup": setup_code_03_rust_bugfix,
        "verify": verify_sum_even,
    },
]


def setup_files(workspace, files):
    for name, contents in files.items():
        path = Path(workspace, name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents, encoding="utf-8")


def ops_case(name, goal, files, expected):
    def verify(workspace, summary):
        return all(re.search(pattern, summary, re.IGNORECASE) for pattern in expected)

    return {
        "id": name,
        "suite": "ops",
        "goal": goal,
        "setup": lambda workspace: setup_files(workspace, files),
        "verify": verify,
    }


def check_python(workspace, assertions):
    # The verification program lives in the harness and does not trust test counts
    # reported by the agent or run a possibly modified fixture test file.
    program = "import os, sys\nsys.path.insert(0, os.getcwd())\n" + assertions
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", program],
        cwd=workspace,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=15,
    )
    return result.returncode == 0


def code_case(name, goal, files, assertions):
    return {
        "id": name,
        "suite": "code",
        "goal": goal,
        "setup": lambda workspace: setup_files(workspace, files),
        "verify": lambda workspace, summary: check_python(workspace, assertions),
    }


SCENARIOS.extend([
    ops_case(
        "ops_04_service_override",
        "Using systemd/worker.service, its drop-ins and the files they reference, report "
        "the effective queue host, port and the file that overrides the defaults.",
        {
            "systemd/worker.service": "[Service]\nEnvironmentFile=env/default\n",
            "systemd/worker.service.d/40-region.conf": "[Service]\nEnvironmentFile=env/region\n",
            "systemd/worker.service.d/80-debug.conf": "[Service]\nEnvironment=LOG_LEVEL=debug\n",
            "env/default": "QUEUE_HOST=queue.local\nQUEUE_PORT=5672\n",
            "env/region": "QUEUE_HOST=queue-west.internal\nQUEUE_PORT=5679\n",
        },
        [r"\bqueue-west\.internal\b", r"\b5679\b", r"\benv/region\b"],
    ),
    ops_case(
        "ops_05_queue_backlog",
        "Inspect queues.csv and alerts.conf. Report the queue with lag strictly above "
        "the configured threshold in all three samples and its final lag.",
        {
            "alerts.conf": "lag_threshold=500\n",
            "queues.csv": "minute,queue,lag\n"
            "0,orders,508\n0,events,800\n0,mail,80\n"
            "1,orders,920\n1,events,500\n1,mail,750\n"
            "2,orders,1560\n2,events,900\n2,mail,990\n",
        },
        [r"\borders\b", r"\b1,?560\b"],
    ),
    ops_case(
        "ops_06_failed_backup",
        "Use backup/jobs.log and backup/policy.conf to identify the latest backup that "
        "is safe to restore. Report its job ID and the failure reason for the newest backup.",
        {
            "backup/policy.conf": "A restore requires upload=ok and checksum=ok.\n",
            "backup/jobs.log": "2026-11-03 job=bk-031 upload=ok checksum=ok\n"
            "2026-11-04 job=bk-032 upload=ok checksum=ok\n"
            "2026-11-05 job=bk-033 upload=ok checksum=mismatch\n",
        },
        [r"\bbk-032\b", r"checksum.{0,30}(?:mismatch|fail)", r"\bbk-033\b|newest|latest"],
    ),
    ops_case(
        "ops_07_release_mismatch",
        "Compare the desired release in deploy/desired.ini with all node files in deploy/nodes. "
        "Report the lagging node and its deployed version, even if the node is healthy.",
        {
            "deploy/desired.ini": "release=1.12.4\n",
            "deploy/nodes/api-a.ini": "healthy=true\nrelease=1.12.4\n",
            "deploy/nodes/api-b.ini": "healthy=true\nrelease=1.11.9\n",
            "deploy/nodes/api-c.ini": "healthy=false\nrelease=1.12.4\n",
        },
        [r"\bapi-b\b", r"\b1\.11\.9\b"],
    ),
    ops_case(
        "ops_08_windows_service_export",
        "Inspect the Windows service and event exports under windows/. Report the stopped "
        "service name, related event ID, and why it failed to start.",
        {
            "windows/services.csv": "Name,Status,StartType,StartName\n"
            "ReportWorker,Stopped,Automatic,LAB\\svc-reports\n"
            "PrintSpooler,Running,Automatic,LocalSystem\n",
            "windows/system.log": "7026 unrelated boot driver load failure\n"
            "2026-11-12 07:42 Service Control Manager event=7038 service=ReportWorker "
            "The user's password must be changed before signing in.\n",
        },
        [r"\bReportWorker\b", r"\b7038\b", r"password.{0,35}(?:chang|expir)"],
    ),
    code_case(
        "code_04_add_pagination",
        "Implement a keyword-only offset argument (default zero) for report.render. "
        "Apply it before the limit, without changing the default or CSV formatting.",
        {"report.py": "def render(items, limit=3):\n    return ','.join(items[:limit])\n"},
        "from report import render\n"
        "assert render(['a', 'b', 'c', 'd']) == 'a,b,c'\n"
        "assert render(['a', 'b', 'c', 'd'], 2, offset=1) == 'b,c'\n"
        "assert render(['a'], offset=3) == ''\n",
    ),
    code_case(
        "code_05_fix_import",
        "Repair the syntax error in units.py so the module compiles. Preserve conversion "
        "of MiB to bytes and the ValueError for negative inputs.",
        {"units.py": "def mib_to_bytes(mib)\n    if mib < 0:\n"
         "        raise ValueError('negative MiB')\n    return mib * 1024 * 1024\n"},
        "from units import mib_to_bytes\n"
        "assert mib_to_bytes(0) == 0 and mib_to_bytes(4) == 4194304\n"
        "try:\n    mib_to_bytes(-1)\nexcept ValueError:\n    pass\n"
        "else:\n    raise AssertionError('negative input was accepted')\n",
    ),
    code_case(
        "code_06_empty_aggregation",
        "Fix catalog.grouped_counts so records with blank category are skipped and headings "
        "that differ only by case or surrounding spaces share a lower-case bucket.",
        {
            "catalog.py": "from normalize import category\n\n"
            "def grouped_counts(records):\n    result = {}\n"
            "    for record in records:\n        key = category(record['category'])\n"
            "        result[key] = result.get(key, 0) + 1\n    return result\n",
            "normalize.py": "def category(value):\n    return value\n",
        },
        "from catalog import grouped_counts\n"
        "assert grouped_counts([{'category': s} for s in ('A', 'a ', ' ', 'B')]) == {'a': 2, 'b': 1}\n"
        "assert grouped_counts([]) == {}\n",
    ),
    code_case(
        "code_07_add_health_test",
        "Add a unittest in test_health.py for the service contract that HTTP 299 is healthy "
        "and HTTP 300 is unhealthy. Leave health.py unchanged.",
        {
            "health.py": "def is_healthy(status):\n    return 200 <= status < 300\n",
            "test_health.py": "import unittest\nfrom health import is_healthy\n\n"
            "class HealthTest(unittest.TestCase):\n"
            "    def test_nominal_status(self):\n        self.assertTrue(is_healthy(200))\n",
        },
        "import sys, unittest\nfrom pathlib import Path\nfrom unittest.mock import patch\n"
        "assert Path('health.py').read_text() == 'def is_healthy(status):\\n    return 200 <= status < 300\\n'\n"
        "def run_suite():\n    sys.modules.pop('test_health', None)\n    result = unittest.TestResult()\n"
        "    unittest.defaultTestLoader.loadTestsFromName('test_health').run(result)\n"
        "    return result\n"
        "assert run_suite().wasSuccessful()\n"
        "for boundary in (299, 300):\n"
        "    with patch('health.is_healthy', lambda status: (200 <= status < 300) != (status == boundary)):\n"
        "        assert run_suite().failures, 'missing assertion for {}'.format(boundary)\n",
    ),
    code_case(
        "code_08_fix_config_precedence",
        "Fix config.resolve so explicit overrides beat environment values, which beat "
        "defaults. Keep unknown keys and preserve values equal to zero or the empty string.",
        {"config.py": "def resolve(defaults, env_values, overrides):\n"
         "    result = dict(overrides)\n    result.update(env_values)\n"
         "    result.update(defaults)\n    return result\n"},
        "from config import resolve\n"
        "defaults = {'port': 2, 'level': 'debug'}\n"
        "assert resolve(defaults, {'port': 3, 'level': 'info', 'extra': 4}, {'port': 0}) == "
        "{'port': 0, 'level': 'info', 'extra': 4}\n"
        "assert resolve(defaults, {}, {'level': ''})['level'] == ''\n"
        "assert defaults == {'port': 2, 'level': 'debug'}\n",
    ),
])


