r"""Freeze public benchmark *metadata* offline (Python 3.11+ for Harbor TOML).

Export one pinned SWE-bench split as JSON or JSONL with instance_id, repo,
base_commit and problem_statement. Hugging Face rows API pages also work.
Supply a pinned Terminal-Bench 2 checkout or JSON[L] rows with id, category
and instruction. Only task.toml and instruction.md are opened in a checkout.
Select relevant categories explicitly for an operations-only subset.

  python -B bench/public_tasks.py freeze --swe swe.jsonl --swe-suite lite \
      --swe-revision <git-sha> --terminal terminal-bench-2 \
      --terminal-revision <git-sha> --counts 6,2,2 --seed ferrite-v1 --out tasks.lock
  python -B bench/public_tasks.py verify --lock tasks.lock --sha256 <saved-digest> \
      --swe swe.jsonl --terminal terminal-bench-2

Keep the digest in an independent experiment record. The lock binds the
projected inputs and caller-supplied source revisions. The external runner
must pin the environment and evaluator separately, and pass only goal to
the model. Do not mount the source export or lock in an agent workspace.
"""

import argparse
import hashlib
import json
import re
from pathlib import Path


SOURCES = {
    "swe-bench-lite": "https://huggingface.co/datasets/SWE-bench/SWE-bench_Lite",
    "swe-bench-verified": "https://huggingface.co/datasets/SWE-bench/SWE-bench_Verified",
    "terminal-bench": "https://github.com/harbor-framework/terminal-bench-2",
}
SPLITS = ("dev", "validation", "test")
NAME = r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*"


def _encode(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def _hash(value):
    return hashlib.sha256(_encode(value)).hexdigest()


def _text(value, label, pattern=None):
    if (not isinstance(value, str) or not value.strip() or "\0" in value
            or (pattern and not re.fullmatch(pattern, value))):
        raise ValueError(f"invalid or missing {label}")
    return value


def _json_rows(path):
    raw = Path(path).read_text(encoding="utf-8-sig")
    try:
        rows = json.loads(raw)
    except json.JSONDecodeError:
        rows = [json.loads(line) for line in raw.splitlines() if line.strip()]
    if isinstance(rows, dict):
        rows = rows.get("rows", [rows])
    if not isinstance(rows, list):
        raise ValueError("expected a JSON row array or JSONL")
    for item in rows:
        if isinstance(item, dict) and "row" in item:
            item = item["row"]
        if not isinstance(item, dict):
            raise ValueError("invalid task row")
        yield item


def _terminal_rows(path):
    root = Path(path)
    if not root.is_dir():
        yield from _json_rows(path)
        return
    import tomllib

    for folder in root.iterdir():
        if folder.is_symlink():
            raise ValueError("symlinks not allowed in task catalog")
        if not folder.is_dir():
            continue
        config, prompt = folder / "task.toml", folder / "instruction.md"
        if config.is_symlink() or prompt.is_symlink():
            raise ValueError("symlinks not allowed in task metadata")
        if not config.exists() and not prompt.exists():
            continue
        if not config.is_file() or not prompt.is_file():
            raise ValueError("incomplete Harbor metadata")
        metadata = tomllib.loads(config.read_text(encoding="utf-8")).get("metadata", {})
        yield {"id": folder.name, "instruction": prompt.read_text(encoding="utf-8"),
               "category": metadata.get("category", "uncategorized")}


def _project(dataset, revision, row):
    # Positive field list. In particular, never forward patches, hints, test
    # names, verifier scripts, environment variables or reference solutions.
    if dataset == "terminal-bench":
        task_id = _text(row.get("id"), "task ID", NAME)
        details = {
            "suite": "ops", "goal": _text(row.get("instruction"), "instruction"),
            "category": _text(row.get("category", "uncategorized"), "category"),
            "path": _text(row.get("path", task_id), "task path", rf"{NAME}(/{NAME})*"),
        }
    else:
        task_id = _text(row.get("instance_id"), "instance_id", NAME)
        details = {
            "suite": "code", "goal": _text(row.get("problem_statement"), "problem_statement"),
            "repo": _text(row.get("repo"), "repo", rf"{NAME}/{NAME}"),
            "base_commit": _text(row.get("base_commit"), "base_commit", r"[a-f0-9]{40}"),
        }
    return {"id": f"{dataset}/{task_id}", "dataset": dataset, "task_id": task_id,
            "revision": revision, **details}


def _build(swe, terminal, *, swe_suite, swe_revision, terminal_revision, seed, counts,
           terminal_categories):
    _text(seed, "seed")
    if len(counts) != len(SPLITS) or any(type(n) is not int or n <= 0 for n in counts):
        raise ValueError("counts must be three positive integers per dataset")
    categories = sorted({_text(c, "category") for c in terminal_categories})
    if swe is None and terminal is None:
        raise ValueError("supply at least one public task catalog")
    if not terminal and categories:
        raise ValueError("terminal categories require a terminal catalog")
    sources = {}
    splits = {s: [] for s in SPLITS}
    selected = {}
    seen_goals = set()
    catalogs = []
    if swe is not None:
        if swe_suite not in ("lite", "verified"):
            raise ValueError("invalid SWE suite")
        catalogs.append((f"swe-bench-{swe_suite}", swe_revision, _json_rows(swe)))
    if terminal is not None:
        catalogs.append(("terminal-bench", terminal_revision, _terminal_rows(terminal)))
    for dataset, revision, rows in catalogs:
        _text(revision, "pinned source revision", r"[a-f0-9]{40}([a-f0-9]{24})?")
        catalog = {}
        for row in rows:
            task = _project(dataset, revision, row)
            if task["id"] in catalog:
                raise ValueError("duplicate task ID")
            catalog[task["id"]] = task
        sources[dataset] = {
            "revision": revision, "url": SOURCES[dataset],
            "rows": len(catalog), "catalog_sha256": _hash(catalog),
        }
        eligible = list(catalog.values())
        if dataset == "terminal-bench" and categories:
            if set(categories) - {t["category"] for t in eligible}:
                raise ValueError("unknown terminal category")
            eligible = [t for t in eligible if t["category"] in categories]
        if len(eligible) < sum(counts):
            raise ValueError(f"too few eligible {dataset} tasks for requested splits")
        # Shuffle by immutable identity only, independent of file order and
        # test content. Take one non-overlapping slice per split.
        eligible.sort(key=lambda t: _hash([seed, t["id"]]))
        start = 0
        for split, count in zip(SPLITS, counts):
            for task in eligible[start:start + count]:
                prompt = " ".join(task["goal"].split())
                if prompt in seen_goals:
                    raise ValueError("duplicate prompt in selected tasks")
                seen_goals.add(prompt)
                selected[task["id"]] = task
                splits[split].append({"id": task["id"], "sha256": _hash(task)})
            start += count
    return {"version": 1, "seed": seed, "counts": list(counts), "sources": sources,
            "terminal_categories": categories, "splits": splits}, selected


def freeze(out, *, swe=None, terminal=None, swe_suite="lite", swe_revision=None,
           terminal_revision=None, seed, counts=(6, 2, 2), terminal_categories=()):
    """Create one new lock. Record the returned SHA-256 outside this file."""
    lock, _ = _build(swe, terminal, swe_suite=swe_suite, swe_revision=swe_revision,
                     terminal_revision=terminal_revision, seed=seed, counts=counts,
                     terminal_categories=terminal_categories)
    data = _encode(lock) + b"\n"
    with Path(out).open("xb") as stream:
        stream.write(data)
    return hashlib.sha256(data).hexdigest()


def _verified(lock, sha256, swe, terminal):
    raw = Path(lock).read_bytes()
    if hashlib.sha256(raw).hexdigest() != sha256:
        raise ValueError("lock fingerprint mismatch")
    saved = json.loads(raw)
    sources = saved["sources"]
    suite = "verified" if "swe-bench-verified" in sources else "lite"
    rebuilt, tasks = _build(
        swe, terminal, swe_suite=suite,
        swe_revision=sources.get(f"swe-bench-{suite}", {}).get("revision"),
        terminal_revision=sources.get("terminal-bench", {}).get("revision"),
        seed=saved["seed"], counts=saved["counts"],
        terminal_categories=saved["terminal_categories"],
    )
    if _encode(rebuilt) + b"\n" != raw:
        raise ValueError("catalog or split differs from frozen lock")
    return rebuilt, tasks


def load_split(lock, sha256, split, *, swe=None, terminal=None):
    """Return only the requested runner inputs after full lock verification."""
    if split not in SPLITS:
        raise ValueError("unknown split")
    verified, tasks = _verified(lock, sha256, swe, terminal)
    return [tasks[ref["id"]] for ref in verified["splits"][split]]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    create = commands.add_parser("freeze")
    check = commands.add_parser("verify")
    for cmd in (create, check):
        cmd.add_argument("--swe")
        cmd.add_argument("--terminal")
    create.add_argument("--swe-suite", choices=("lite", "verified"), default="lite")
    create.add_argument("--swe-revision")
    create.add_argument("--terminal-revision")
    create.add_argument("--terminal-category", action="append", default=[])
    create.add_argument("--seed", required=True)
    create.add_argument("--counts", default="6,2,2", help="dev,validation,test per dataset")
    create.add_argument("--out", required=True)
    check.add_argument("--lock", required=True)
    check.add_argument("--sha256", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "freeze":
            digest = freeze(args.out, swe=args.swe, terminal=args.terminal, swe_suite=args.swe_suite,
                            swe_revision=args.swe_revision, terminal_revision=args.terminal_revision,
                            terminal_categories=args.terminal_category, seed=args.seed,
                            counts=[int(n) for n in args.counts.split(",")])
            saved = json.loads(Path(args.out).read_bytes())
        else:
            digest = args.sha256
            saved, _ = _verified(args.lock, digest, args.swe, args.terminal)
    except FileExistsError:
        parser.error("refusing to overwrite an existing lock")
    except (OSError, ValueError, TypeError, KeyError, AttributeError) as error:
        # Do not echo task paths, prompts or malformed held-out metadata.
        parser.error(str(error) if type(error) is ValueError else "invalid lock or catalog input")
    print(json.dumps({"sha256": digest, "counts": {s: len(saved["splits"][s]) for s in SPLITS}}))


if __name__ == "__main__":
    main()
