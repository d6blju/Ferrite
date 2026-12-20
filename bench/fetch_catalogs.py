"""Download public task inputs to JSONL with Python 3.11+, no credentials.

  python -B bench/fetch_catalogs.py --out catalogs [--ipv4]

Only use the exported JSONL files as inputs to public_tasks.py. The public
Hugging Face /rows endpoint sends complete records. We project each page
in memory, discarding gold/test fields before writing anything to disk.
The API follows the current dataset revision, so any upstream refresh
requires an explicit pin review. Preserve the exports to replay old locks.
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import hashlib
import http.client
import json
from pathlib import Path
import re
import socket
import time
import tomllib
import urllib.error
import urllib.request

from public_tasks import NAME, _encode, _project


SWE_REVISION = "b0dde1093fe417d83b7184254edf8199c1f0dff5"
TERMINAL_REVISION = "2fd12b88aafdd04a52c298e3940bcb189f9766d6"
SWE_URL = ("https://datasets-server.huggingface.co/rows?"
           "dataset=SWE-bench%2FSWE-bench_Lite&config=default&split=test")
SWE_COUNT = 300
TERMINAL_REPO = "harbor-framework/terminal-bench-2"
TREE_URL = f"https://api.github.com/repos/{TERMINAL_REPO}/git/trees/{TERMINAL_REVISION}?recursive=1"
RAW_URL = f"https://raw.githubusercontent.com/{TERMINAL_REPO}/{TERMINAL_REVISION}"


def _get(url, limit):
    """Only fixed HTTPS sources. No authorization or agent credentials."""
    request = urllib.request.Request(url, headers={"User-Agent": "Ferrite-public-catalogs/1"})
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                if response.geturl() != url:
                    raise RuntimeError("unexpected catalog redirect")
                data = response.read(limit + 1)
                if len(data) > limit:
                    raise RuntimeError("oversized catalog response")
                return data, response.headers
        except urllib.error.HTTPError as error:
            if attempt == 2 or error.code not in (408, 429, 500, 502, 503, 504):
                raise RuntimeError(f"catalog HTTP {error.code}") from None
        except (OSError, http.client.HTTPException):
            if attempt == 2:
                raise RuntimeError("catalog network error") from None
        time.sleep(2 ** attempt)


def swe_rows():
    fields = ("instance_id", "repo", "base_commit", "problem_statement")
    rows = []
    while len(rows) < SWE_COUNT:
        size = min(50, SWE_COUNT - len(rows))
        url = f"{SWE_URL}&offset={len(rows)}&length={size}"
        raw, headers = _get(url, 16 * 1024 * 1024)
        if headers.get("X-Revision") != SWE_REVISION:
            raise RuntimeError("SWE-bench upstream revision mismatch")
        page = json.loads(raw)
        if (page["num_rows_total"] != SWE_COUNT or page.get("partial")
                or not 0 < len(page["rows"]) <= size):
            raise RuntimeError("incomplete SWE-bench page")
        for item in page["rows"]:
            if item["row_idx"] != len(rows) or set(fields).intersection(item.get("truncated_cells", ())):
                raise RuntimeError("inconsistent SWE-bench row")
            row = {k: item["row"][k] for k in fields}
            _project("swe-bench-lite", SWE_REVISION, row)
            rows.append(row)
    if len({row["instance_id"] for row in rows}) != SWE_COUNT:
        raise RuntimeError("duplicate SWE-bench record")
    return rows


def _blob(path, expected_sha):
    data, _ = _get(f"{RAW_URL}/{path}", 1024 * 1024)
    blob = f"blob {len(data)}\0".encode() + data
    if hashlib.sha1(blob, usedforsecurity=False).hexdigest() != expected_sha:
        raise RuntimeError("Terminal-Bench metadata blob mismatch")
    return data.decode("utf-8")


def terminal_rows():
    tree = json.loads(_get(TREE_URL, 8 * 1024 * 1024)[0])
    if tree["truncated"]:
        raise RuntimeError("incomplete Terminal-Bench tree")
    tasks = {}
    for entry in tree["tree"]:
        match = re.fullmatch(rf"({NAME})/(task\.toml|instruction\.md)", entry["path"])
        if not match:
            continue
        if entry["type"] != "blob" or entry["mode"] not in ("100644", "100755"):
            raise RuntimeError("unexpected Terminal-Bench metadata file type")
        task_id, name = match.groups()
        tasks.setdefault(task_id, {})[name] = entry["sha"]
    if not tasks or any(len(files) != 2 for files in tasks.values()):
        raise RuntimeError("missing Terminal-Bench metadata")

    def read(task_id):
        files = tasks[task_id]
        config = tomllib.loads(_blob(f"{task_id}/task.toml", files["task.toml"]))
        row = {"id": task_id, "category": config.get("metadata", {}).get("category", "uncategorized"),
               "instruction": _blob(f"{task_id}/instruction.md", files["instruction.md"])}
        _project("terminal-bench", TERMINAL_REVISION, row)
        return row

    with ThreadPoolExecutor(max_workers=6) as pool:
        return list(pool.map(read, sorted(tasks)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--ipv4", action="store_true")
    args = parser.parse_args(argv)
    swe, terminal = args.out / "swe.jsonl", args.out / "terminal.jsonl"
    if swe.exists() or terminal.exists():
        parser.error("refusing to overwrite an existing catalog")
    resolver = socket.getaddrinfo
    if args.ipv4:
        def ipv4(host, port, family=0, *rest, **kwargs):
            return resolver(host, port, family or socket.AF_INET, *rest, **kwargs)
        socket.getaddrinfo = ipv4
    try:
        issues = swe_rows()
        tasks = terminal_rows()
        args.out.mkdir(parents=True, exist_ok=True)
        for output, rows in ((swe, issues), (terminal, tasks)):
            with output.open("xb") as stream:
                for row in rows:
                    stream.write(_encode(row) + b"\n")
    except RuntimeError as error:
        parser.error(str(error))
    except (KeyError, TypeError, ValueError, AttributeError, OSError):
        parser.error("invalid catalog response or output path")
    finally:
        socket.getaddrinfo = resolver
    print(json.dumps({"swe-bench-lite": len(issues), "terminal-bench": len(tasks),
                      "categories": Counter(t["category"] for t in tasks)}, sort_keys=True))


if __name__ == "__main__":
    main()
