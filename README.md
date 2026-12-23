# Ferrite

Ferrite is a Rust-based, token-efficient agent runtime daemon (`ferrited`) and CLI (`ferctl`) for long-horizon coding, systems operations, and multi-device automation.

## Why Ferrite

Standard tool-calling agent loops grow expensive and fragile on long tasks: raw command output and full file reads accumulate across turns, input tokens scale roughly quadratically with turn count, and crashes or malformed replies cause wasted replays.

Ferrite addresses these problems at the runtime layer:

- **Bounded context & cache-friendly prompts** — Keeps the system prefix stable for prompt caching, applies sliding-window context folding (`fe-ctx`), and pages large outputs behind handles queried via `mem_read` (`fe-io`).
- **Structured code editing** — Provides Tree-sitter outlines, qualified symbol lookup (`Class.method`), scoped `find`, and version-guarded `patch` / `write` operations that prevent stale overwrites and reject edits to `.git` metadata (`fe-code`).
- **Read-only `probe` & `explore` tools** — Runs sandboxed multi-step read-only Python inspection scripts (`probe`, enforced with PEP 578 `sys.addaudithook`) to aggregate local files/logs in a single turn, and supports an isolated read-only exploration subagent (`explore`) that returns only a compact summary (≤ 4 KB) to the parent context while logging usage to the parent WAL (`ferrited`).
- **Risk-tiered execution & safety gates** — Classifies shell commands from `R0` (strictly read-only whitelist) to `R3` (approval required), with foreground/async supervision, command auditing, `.git` metadata write protection, and repeat/short-cycle/no-progress guards (`fe-exec`, `fe-sandbox`).
- **Crash-safe WAL recovery** — Persists LLM requests, responses, steps, checkpoints, and file versions in an append-only write-ahead log so interrupted tasks recover without replaying completed turns (`fe-wal`, `fe-task`).
- **Multi-device & integration adapters** — Includes modules for SSH (`fe-ssh`), Windows PowerShell/WinRM/UIA (`fe-win`, `fe-uia`), VM lifecycle (`fe-vm`), device registry & credential vault (`fe-devices`), browser accessibility pruning (`fe-browser`), and messaging gateways (`fe-gateway`).
- **Reproducible evaluation harness** — Ships a multi-arm Python benchmark and auditing suite (`bench/p0_eval.py`, `bench/real_llm_bench.py`, `bench/p0_actions.py`) comparing strong baselines against Ferrite with exact token, cache-hit, turn, and USD accounting.

## Repository Structure

| Path | Description |
|---|---|
| `bins/ferrited` | Main runtime daemon managing tasks, LLM calls, WAL recovery, tools, and execution |
| `bins/ferctl` | CLI client for submitting tasks, inspecting timelines, and controlling `ferrited` |
| `bins/ferrite-init` | Init helper for container/runtime environments |
| `bins/fe-uia` | Windows UI Automation helper binary |
| `crates/fe-proto` | Wire protocol and shared risk/target types |
| `crates/fe-dsl` | Primitive call definitions and parsers (the legacy batch DSL is disabled; native tool calling is the default) |
| `crates/fe-wal` | Append-only WAL with CRC verification and recovery rules |
| `crates/fe-io` | Output sanitization, LRU handle pool, and inline/paged formatting |
| `crates/fe-ctx` | Prompt prefix management and sliding-window context folding |
| `crates/fe-task` | Task state machine and verification tracking |
| `crates/fe-llm` | OpenAI-compatible (DeepSeek) & Anthropic clients and native tool schemas |
| `crates/fe-exec` | Strict `R0`–`R3` command classifier, process group runner, and playbooks |
| `crates/fe-code` | Tree-sitter symbol lookup, scoped `find`, versioned `write`/`patch`, and test parsers |
| `crates/fe-sandbox` | Path guard, cgroup, egress policy, and warm pool primitives |
| `crates/fe-devices`, `fe-ssh`, `fe-win`, `fe-vm`, `fe-browser`, `fe-gateway` | Remote host, credential vault, VM, browser, and notification adapters |
| `bench/` | Multi-arm evaluation harness, unit tests, and Linux daemon regression tests |
| `docs/` | Protocol specification ([`dsl-spec.md`](docs/dsl-spec.md)), evaluation protocol ([`p0-evaluation.md`](docs/p0-evaluation.md)), and verification ledger ([`verification-ledger.md`](docs/verification-ledger.md)) |

## Quick Start

### Build and run Rust tests

```bash
cargo test --workspace
cargo build --bins
```

### Run Python benchmark & daemon tests

```bash
python3 -B -m unittest discover -s bench -p "test_*.py" -v
```

> Daemon integration tests require Linux (`ferrited` / `ferctl` built in `target/debug` or pointed to by `FE_P0_BIN_DIR`) and Python 3.8+. The `probe` unit tests also need Python 3.8+ (PEP 578) and fail on older hosts; set `FE_ALLOW_SKIP_PROBE=1` to skip them on purpose.

### Run the daemon and submit a task

```bash
install -m 600 /dev/null ~/.ferrite-key && printf '%s' "$DEEPSEEK_API_KEY" > ~/.ferrite-key

./target/debug/ferrited \
  --api-key-file ~/.ferrite-key \
  --socket /tmp/ferrite.sock \
  --data-dir /tmp/ferrite-data \
  --workspace /path/to/repo \
  --llm deepseek \
  --model deepseek-flash \
  --tool-mode native

./target/debug/ferctl --socket /tmp/ferrite.sock run --wait "Inspect and summarize failing tests"
```

Prefer `--api-key-file` over `DEEPSEEK_API_KEY=...`: a key passed in the environment stays readable in `/proc/<pid>/environ` for the daemon's lifetime. Run `ferrited` as a non-root user so its `PR_SET_DUMPABLE=0` hardening keeps other processes out of its `/proc/<pid>/{environ,mem}`.

## Documentation

- [P0 Evaluation Protocol](docs/p0-evaluation.md)
- [Native Tool & Legacy DSL Specification](docs/dsl-spec.md) (the batch DSL is historical; `--tool-mode dsl` is rejected)
- [Development Plan](ferrite_dev_plan.md)
- [Verification Ledger](docs/verification-ledger.md)

## License

This project is licensed under the [MIT License](LICENSE).
