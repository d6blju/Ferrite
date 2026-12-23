# AGENTS.md

Guidelines for coding agents working in the Ferrite repository.

## Repository Overview

Ferrite is a Rust workspace implementing a token-efficient agent runtime daemon and CLI targeting Linux (`UnixStream`, `libc`, `std::os::unix`):

- `bins/ferrited` — main runtime daemon (task loop, LLM calls, WAL recovery, `probe`, `explore`, command auditing)
- `bins/ferctl` — CLI client for submitting tasks and inspecting timelines
- `bins/ferrite-init` / `bins/fe-uia` — init helper and Windows UIA helper
- `crates/fe-*` — core crates (`fe-proto`, `fe-dsl`, `fe-wal`, `fe-io`, `fe-ctx`, `fe-task`, `fe-llm`, `fe-exec`, `fe-code`, `fe-sandbox`, `fe-devices`, `fe-ssh`, `fe-win`, `fe-vm`, `fe-browser`, `fe-gateway`)
- `bench/` — multi-arm evaluation harness and Python integration tests
- `docs/` — protocol specs and verification ledger

## Test & Build Environment

When developing on a host without `cargo`, `rustc`, or a Linux runtime, run Rust compilation, unit tests, and Linux daemon tests on a remote Linux test host configured in the local gitignored `.env`:

- `FERRITE_TEST_HOST` — remote Linux host address
- `FERRITE_TEST_USER` — SSH user
- `FERRITE_TEST_PORT` — SSH port
- `FERRITE_TEST_SSH_KEY` — local path to the SSH private key (never commit the key)
- `FERRITE_TEST_SSH_OPTS` — SSH options (e.g. `-o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=5`)
- `FERRITE_TEST_REMOTE_DIR` — remote workspace directory for synced sources
- `FERRITE_TEST_REMOTE_CARGO_BIN` — remote directory containing `cargo` / `rustc`

### Verify SSH Connectivity (PowerShell)

Load values from `.env` and run:

```powershell
ssh -i "$env:FERRITE_TEST_SSH_KEY" $env:FERRITE_TEST_SSH_OPTS -p $env:FERRITE_TEST_PORT "$env:FERRITE_TEST_USER@$env:FERRITE_TEST_HOST" 'export PATH=$FERRITE_TEST_REMOTE_CARGO_BIN:$PATH; uname -a; rustc --version; cargo --version; python3 --version'
```

### Sync & Run Tests on Remote Host (PowerShell)

Always exclude `target`, `.git`, `.env`, `*.wal`, `.ferrite`, and `__pycache__` when syncing:

```powershell
cmd /c "tar -cf - --exclude=target --exclude=.git --exclude=.env --exclude=*.wal --exclude=.ferrite --exclude=__pycache__ -C . . | ssh -i `"$env:FERRITE_TEST_SSH_KEY`" -o IdentitiesOnly=yes $env:FERRITE_TEST_USER@$env:FERRITE_TEST_HOST `"mkdir -p $env:FERRITE_TEST_REMOTE_DIR && tar -xf - -C $env:FERRITE_TEST_REMOTE_DIR`""

# Run full workspace tests or target specific crates
ssh -i "$env:FERRITE_TEST_SSH_KEY" -o IdentitiesOnly=yes "$env:FERRITE_TEST_USER@$env:FERRITE_TEST_HOST" "export PATH=$FERRITE_TEST_REMOTE_CARGO_BIN:`$PATH; cd $env:FERRITE_TEST_REMOTE_DIR && cargo test --workspace"
```

### Python Compatibility Note

- PEP 578 `sys.addaudithook` used by `bins/ferrited/src/probe.rs` requires **Python 3.8+**. On older Linux distributions (e.g. Python 3.6), `probe` audit-hook unit tests require a newer Python binary or container.

## Engineering Conventions

- **WAL compatibility**: In `crates/fe-wal/src/lib.rs`, always append new `WalRecord` enum variants at the **end** of the enum to preserve existing postcard discriminants.
- **Secrets**: Never commit `.env`, SSH private keys, host IPs, local key paths, or API keys (`DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.).
- **Sandboxing & read-only tools**:
  - Keep `fe-exec` child process environments cleared and filtered through an explicit allowlist.
  - Keep `PathGuard` blocking sensitive paths including `/proc/*/environ` and `/proc/*/mem`.
  - Keep `probe` and `explore` strictly read-only, and keep `explore` subagent WAL records isolated from parent `LlmResponse` / `StepBegin` / `StepEnd` records.
- **No-progress & turn accounting**: Non-`exec` observation tickets must not reset `exec` repeat streaks in `observe.rs`, and turn limits in `ferrited` must track actual `task.turns` rather than raw loop iterations.
