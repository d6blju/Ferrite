import json
import re
import tempfile
import unittest
from collections import Counter, defaultdict
from datetime import datetime, timedelta

import ops_holdout as oh

BY_ID = {c["id"]: c for c in oh.OPS_HOLDOUT}


class GradingTests(unittest.TestCase):
    def test_twenty_unique_hidden_answer_tasks(self):
        self.assertEqual(len(oh.OPS_HOLDOUT), 20)
        self.assertEqual(len(BY_ID), 20)
        for case in oh.OPS_HOLDOUT:
            self.assertEqual(case["suite"], "ops_holdout")
            self.assertNotIn("test_", " ".join(case["files"]), case["id"])

    def test_generation_is_deterministic(self):
        again = {c["id"]: c["files"] for c in (b() for b in oh.BUILDERS)}
        for case_id, files in again.items():
            self.assertEqual(files, BY_ID[case_id]["files"], case_id)

    def test_grader_accepts_reference_and_rejects_decoys(self):
        for case in oh.OPS_HOLDOUT:
            with tempfile.TemporaryDirectory() as ws:
                case["setup"](ws)
                verify = case["verify"]
                self.assertTrue(verify(ws, case["reference"]), case["id"])
                self.assertFalse(verify(ws, case["decoy"]), case["id"])
                self.assertFalse(verify(ws, ""), case["id"])
                self.assertFalse(verify(ws, None), case["id"])
                # A correct answer padded with a decoy is still wrong.
                self.assertFalse(verify(ws, case["reference"] + " " + case["decoy"].split()[0]), case["id"])
                # Reporting only part of a multi-value answer is wrong.
                parts = case["reference"].split()
                if len(parts) > 1:
                    self.assertFalse(verify(ws, parts[0]), case["id"])


def file(case_id, name):
    return BY_ID[case_id]["files"][name]


class GroundTruthTests(unittest.TestCase):
    """Recompute every answer from the generated files, independently of the generators."""

    def answer(self, case_id):
        return set(BY_ID[case_id]["reference"].split())

    def test_server_errors(self):
        counts = Counter(line.split()[0] for line in file("ops_h01_server_errors", "logs/access.log").splitlines()
                         if re.search(r'" 5\d\d ', line))
        (top, n), (_, second) = counts.most_common(2)
        self.assertGreater(n, second)
        self.assertEqual({top}, self.answer("ops_h01_server_errors"))

    def test_slow_endpoint(self):
        total, count = defaultdict(int), Counter()
        for line in file("ops_h02_slow_endpoint", "latency.log").splitlines():
            _, _, path, ms = line.split()
            total[path] += int(ms)
            count[path] += 1
        means = {p: total[p] / count[p] for p in total if count[p] >= 20}
        self.assertEqual({max(means, key=means.get)}, self.answer("ops_h02_slow_endpoint"))
        self.assertEqual(max(total, key=lambda p: total[p] / count[p]), "/v1/export")

    def test_error_minute(self):
        per = Counter(line[11:16] for line in file("ops_h03_error_minute", "app.log").splitlines() if " ERROR " in line)
        self.assertEqual({per.most_common(1)[0][0]}, self.answer("ops_h03_error_minute"))

    def test_disk_owner(self):
        total = Counter()
        for line in file("ops_h08_disk_owner", "du.csv").splitlines()[1:]:
            _, owner, size = line.split(",")
            total[owner] += int(size)
        self.assertEqual({total.most_common(1)[0][0]}, self.answer("ops_h08_disk_owner"))

    def test_restart_loop(self):
        rows = []
        for line in file("ops_h10_restart_loop", "journal.log").splitlines():
            m = re.match(r"(\w{3} \d\d \d\d:\d\d:\d\d) host systemd\[1\]: (\S+)\.service: Scheduled", line)
            if m:
                rows.append((datetime.strptime("2026 " + m[1], "%Y %b %d %H:%M:%S"), m[2]))
        last = datetime(2026, 12, 22, 12, 0, 0)
        recent = Counter(u for t, u in rows if t >= last - timedelta(minutes=60))
        self.assertEqual({recent.most_common(1)[0][0]}, self.answer("ops_h10_restart_loop"))
        self.assertEqual(Counter(u for _, u in rows).most_common(1)[0][0], "unit-a")

    def test_old_openssl(self):
        def key(v):
            return [int(p) if p.isdigit() else p for p in re.split(r"[.]", v)]
        old = {r.split(",")[0] for r in file("ops_h12_old_openssl", "inventory.csv").splitlines()[1:]
               if r.split(",")[1] == "openssl" and key(re.sub(r"[a-z]$", "", r.split(",")[2])) < key("3.0.8")}
        # 1.1.1w sorts before 3.0.8 and 3.0.10 sorts after it, unlike string comparison.
        self.assertEqual(old, self.answer("ops_h12_old_openssl"))

    def test_heartbeat_gap(self):
        times = [datetime.strptime(l[:19], "%Y-%m-%d %H:%M:%S")
                 for l in file("ops_h13_heartbeat_gap", "heartbeat.log").splitlines()]
        gap, before = max(((b - a).seconds, a) for a, b in zip(times, times[1:]))
        self.assertEqual({before.strftime("%H:%M:%S"), str(gap)}, self.answer("ops_h13_heartbeat_gap"))

    def test_rate_limit(self):
        per = Counter()
        for line in file("ops_h14_rate_limit", "requests.csv").splitlines()[1:]:
            ts, client = line.split(",")
            per[(int(ts) // 60, client)] += 1
        self.assertEqual({c for (_, c), n in per.items() if n > 100}, self.answer("ops_h14_rate_limit"))

    def test_dns_mismatch(self):
        expected = dict(l.split(",") for l in file("ops_h15_dns_mismatch", "expected.csv").splitlines()[1:])
        bad = set()
        for l in file("ops_h15_dns_mismatch", "zone.txt").splitlines():
            name, _, _, ip = l.split()
            short = name.split(".")[0]
            if short in expected and expected[short] != ip:
                bad.add(short)
        self.assertEqual(bad, self.answer("ops_h15_dns_mismatch"))

    def test_world_writable(self):
        bad = {p for m, p in (l.split() for l in file("ops_h18_world_writable", "perms.txt").splitlines())
               if int(m, 8) & 0o002}
        self.assertEqual(bad, self.answer("ops_h18_world_writable"))

    def test_retry_storm(self):
        bad = Counter(l.split()[0][4:] for l in file("ops_h19_retry_storm", "client.log").splitlines() if "503" in l)
        self.assertEqual({bad.most_common(1)[0][0]}, self.answer("ops_h19_retry_storm"))

    def test_backup_gaps(self):
        sizes = {}
        for l in file("ops_h20_backup_gaps", "backups.txt").splitlines():
            size, name = l.split()
            sizes[datetime.strptime(name[3:11], "%Y%m%d").date()] = int(size)
        day, wrong = datetime(2026, 11, 1).date(), set()
        while day <= datetime(2026, 12, 30).date():
            if sizes.get(day, 0) == 0:
                wrong.add(day.strftime("%Y-%m-%d"))
            day += timedelta(days=1)
        self.assertEqual(wrong, self.answer("ops_h20_backup_gaps"))

    def test_cert_expiry(self):
        today = datetime(2026, 12, 22)
        soon = set()
        for l in file("ops_h07_cert_expiry", "certs.csv").splitlines()[1:]:
            host, exp = l.split(",")
            days = (datetime.strptime(exp, "%Y-%m-%d") - today).days
            if 0 <= days <= 30:
                soon.add(host)
        self.assertEqual(soon, self.answer("ops_h07_cert_expiry"))

    def test_json_users_parse(self):
        users = json.loads(file("ops_h11_admin_no_mfa", "users.json"))
        want = {u["name"] for u in users if u["role"] == "admin" and not u["mfa"] and not u["disabled"]}
        self.assertEqual(want, self.answer("ops_h11_admin_no_mfa"))


class ArmTests(unittest.TestCase):
    def test_guards_arm_is_planned_and_maps_to_daemon_flags(self):
        import p0_eval
        spec = p0_eval.plan(oh.OPS_HOLDOUT[:2], rates=[1, .1, 3], arms="B,C,C3", repeats=3)
        self.assertEqual(spec["arms"], ["B", "C", "C3"])
        self.assertEqual(p0_eval.ARM_ARGS["C3"], ("--repeat-warn", "--done-checklist"))
        self.assertEqual(len(list(p0_eval.schedule(spec))), 2 * 3 * 3)
        self.assertEqual(p0_eval.plan(oh.OPS_HOLDOUT[:1], rates=[1, .1, 3], arms="C3", repeats=3)["arms"], ["C3"])


if __name__ == "__main__":
    unittest.main()
