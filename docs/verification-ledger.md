# Ferrite 测试与验收台账（Verification Ledger）

本台账汇总了 `ferrite_dev_plan.md` 第十二节各阶段（P0–P6）的当前验收状态、已运行的本地/远端单测、真实模型基准（`deepseek-flash`）演化记录，以及仓库外报告与远端回放证据索引。

> 基线提交对照：`e7ff581`（Phase 1–6 核心实现与 mock 验收脚本）-> `e42a142`（P2/P3 真实模型适配修复、基准脚本与台账收口）+ 本轮前缀压缩与 `SafetyClassifier` 配对 `for` 循环 R0 支持优化（见第 2.1 节最新实测构建）。

---

## 1. 阶段验收矩阵（对照 `ferrite_dev_plan.md` 第十二节）

| 阶段 | 计划验收指标 | 已确认结果 | 状态 | 证据来源 |
|---|---|---|---|---|
| **P0** | 对照组跑完运维 + 编程两组基准（各 8 场景），产出基线数据 | 两组 8+8 场景均已跑完多轮与最新复跑；对照组最新编程 8/8 通过（42 轮，折算输入 11,862.2），三轮运维池化 24/24 通过 | **已通过** | `bench/real_llm_bench.py`、`bench/real_llm_cases.py`、`standalone-patch-retest.json`、`ferrite-p0-three-repeats.json` |
| **P1** | 10MB 日志单次返回 < 500 Token；上下文体积有上限；内部循环无自然语言；`kill -9` 后不重放已完成 LLM 请求 | Rust 单元测试 + `bench/ops_bench.py` 覆盖；内部循环仅 DSL 动作，DeepSeek DSML / `<tool_result>` / 代码围栏已在服务端拦截或归一化 | **代码/单测通过**（真实长任务折叠待专项长跑） | `crates/fe-io`、`crates/fe-ctx`、`crates/fe-wal`、Linux workspace 77 项单测 |
| **P2** | 运维基准：**轮数降 >= 50%**、**输入 Token 降 >= 60%**、成功率不低于对照组；零 R2+ 批执行 | 历史三轮（较早构建）含 Nginx 运维组 24/24 通过：折算输入 **-61.8%**（达标）、轮数 **-26.4%**（未达 50%）；去掉 Nginx 后：折算输入 **-24.0%**、轮数 **-10.4%**。R2 拦截已实测生效 | **未达标 / 待复跑** | `ferrite-p0-three-repeats.json`、`repeat-{1,2,3}.json`、`10.0.0.137:/tmp/ferrite-p0.ZyGeqS` |
| **P3** | 编程基准：**输入 Token 降 >= 40%**、**轮数降 >= 30%**、成功率不低于对照组；同一未变文件重复读取零内容返回 (`=same`) | 最新 8 场景复跑（`standalone-patch-retest`）：两组均 **8/8** 通过；轮数 **42 -> 28（-33.3%，达标）**；输出 Token **3,918 -> 1,337（-65.9%）**；折算输入 Token **11,862.2 -> 8,998.2（-24.1%，低于 40% 线）**。`code_02` 跨文件最新 4 轮、0 空转 | **轮数达标 / Token 未达标** | `ferrite-standalone-patch-comparison.json`、`standalone-patch-retest.json` |
| **P4** | SSH/WinRM 10s 熔断；设备探测与 `@alias` 凭据零进 WAL；SSH+pwsh Windows 排障；50 次混沌恢复且 R2+ 零重复 | 已有 Rust 实现 + mock 验收脚本（`bench/phase4_verify.py`） | **仅 Mock 验证**（缺真实远程设备实测） | `bench/phase4_verify.py`、`crates/fe-ssh`、`crates/fe-win`、`crates/fe-devices` |
| **P5** | Win/Mac 跑完两组基准；24h 宿主机内存与虚拟磁盘增量 ~0；强关 VM/重启宿主机自动继续 | 已有 `ferrite-init` / `fe-vm` / `ferctl vm` 实现 + Linux mock 脚本（`bench/phase5_verify.py`） | **仅 Mock 验证**（缺 Win/Mac 24h 与重启实测） | `bench/phase5_verify.py`、`bins/ferrite-init`、`image/` |
| **P6** | 内核隔离拦截；IM 审批与设备登记；UIA 2 步 Windows GUI（< 500 Token/步）；浏览器 3 步表单操作 | 已有 `fe-sandbox` / `fe-gateway` / `fe-browser` / `fe-uia` 实现 + mock 脚本（`bench/phase6_verify.py`） | **仅 Mock 验证**（缺真实隔离、IM、GUI 实测） | `bench/phase6_verify.py`、`crates/fe-sandbox`、`crates/fe-gateway`、`crates/fe-browser`、`bins/fe-uia` |

---

## 2. 编译、单元测试与回放留存索引

### 2.1 Rust Workspace 单测与最新优化构建
- 最新远端 Linux（`10.0.0.137:/tmp/ferrite-p0.ZyGeqS/fixed-src`）全量编译测试（`cargo test --workspace && cargo build --bins`）：**77 passed, 0 failed, 0 ignored**（36 个测试套件全部退出码 0）。
- 本轮新增优化与覆盖验证：
  - `crates/fe-ctx/src/lib.rs`：`default_system_prefix()` 压缩至 **1,796 字节（约 449 est. tokens，较 ~900 tokens 降幅 ~50%）**，保留全部 DSL 与编码/运维行为约束，待复跑真实模型基准验证输入 Token 降幅。
  - `crates/fe-exec/src/classify.rs`：新增配对 `for <ident> in <items>; do <body...>; done` 循环 R0 安全识别（循环体和命令替换仍按原最高风险等级判定，孤立 `done`/未配对循环仍为 R2），解决 `ops_07_release_mismatch` 的 R2 误拦截。
  - 既有近期单测同步通过：
    - `bins/ferrited/src/main.rs`：`source_path_lookup`、`standalone_read_ignores_only_a_separate_trailing_keep`、`tool_result_markup_is_never_an_action`、`repeat_limit_uses_consecutive_parsed_actions`、`normalize_llm_reply_strips_optional_fences`。
    - `bins/ferrited/src/deepseek_dsml.rs`：DeepSeek DSML 单调用解码与非法双补丁/多调用拒绝。
    - `bins/ferrited/src/python_check.rs`：多行 `python3 -c` 脚本路由至 `check test` 及引号/R2/远程拦截校验。
    - `crates/fe-exec/src/executor.rs`：`exec_wrapper_preserves_batch_safety_and_output`。
    - `crates/fe-llm/src/lib.rs`：`openai_payload_appends_to_the_previous_request_until_a_fold`、`openai_usage_parses_deepseek_prompt_cache_hit_tokens`。

### 2.2 远端回放与故障定位日志（`10.0.0.137`）
- 远端留存目录：`10.0.0.137:/tmp/ferrite-p0.ZyGeqS`
- 涵盖回放脚本与日志：
  1. **R2 批拦截回放**：验证批程序内遇到 R2 命令（或未识别命令默认 R2）时立即返回 `BR:R:risk_R2@...` 且不执行该步。
  2. **重复动作终止回放**（`E:REPEATED_ACTION`）：`--repeat-limit 3` 连续相同规范化动作达到阈值后安全终止而非死循环。
  3. **对照组整文件读取核验**：确认对照组在 `ops_01_nginx_502` 等任务中通过 `read_file` / shell 触发的完整读取体积与计费口径。
  4. **非法双补丁批次拦截与 4 轮独立补丁回放**（`standalone_patch_probe.py`）：最新构建上 `INVALID BATCH REPLAY` 通过（双补丁批不执行步骤并在下一轮提示独立补丁+末次检查规则）；4 轮独立 `patch` + 最终 `check` 回放全流程通过且零 `E:CHECK_FAILED`（仅历史脚本第 63–64 行对压缩前系统前缀原文字面量的断言与压缩后前缀不一致）。

---

## 3. 真实模型基准汇总（`deepseek-flash`, `thinking=disabled`, `cache_weight=0.1`）

### 3.1 编程 8 场景：近期迭代演进与最新逐项对比

指标口径：`eff_input_tokens = uncached_tokens + 0.1 * cached_tokens`（其中 `uncached_tokens = prompt_tokens - cached_tokens`）。

| 快照（来源 JSON） | 对照组轮数 | Ferrite 轮数 | 轮数降幅 | 对照组折算输入 | Ferrite 折算输入 | 折算输入降幅 | Ferrite 输出 | 成功率 |
|---|---|---|---|---|---|---|---|---|
| `read-summary-retest.json` | 42 | 30 | -28.6% | 11,907.2 | 9,648.0 | -19.0% | 1,556 (vs 3,870) | 8/8 vs 8/8 |
| `read-summary-final.json` | 42 | 28 | -33.3% | 11,943.4 | 9,167.6 | -23.2% | 1,545 (vs 3,837) | 8/8 vs 8/8 |
| `standalone-patch-retest.json`（最新） | 42 | 28 | **-33.3%** | 11,862.2 | 8,998.2 | **-24.1%** | **1,337** (vs 3,918, -65.9%) | **8/8 vs 8/8** |

最新快照（`standalone-patch-retest.json`）逐场景明细：

| 场景 | 对照组轮数 -> Ferrite 轮数 | 对照组折算输入 -> Ferrite 折算输入 | 折算输入降幅 | Ferrite 未命中 / 命中 | 备注 |
|---|---|---|---|---|---|
| `code_01_python_bugfix` | 5 -> 3 | 1,864.4 -> 1,475.4 | -20.9% | 1,309 / 1,664 | 单文件 `read` -> `patch+check` -> `done` |
| `code_02_python_cross_file` | 8 -> 4 | 2,206.2 -> 1,361.2 | -38.3% | 990 / 3,712 | 最新 4 轮、0 空转（仅 1 轮次实测） |
| `code_03_rust_bugfix` | 4 -> 3 | 1,109.4 -> 1,031.8 | -7.0% | 763 / 2,688 | 单文件修复；前缀占比接近总输入 |
| `code_04_add_pagination` | 5 -> 3 | 1,331.4 -> 881.4 | -33.8% | 651 / 2,304 | 3 轮完成 |
| `code_05_fix_import` | 4 -> 3 | 1,129.2 -> 839.4 | -25.7% | 609 / 2,304 | 3 轮完成 |
| `code_06_empty_aggregation` | 7 -> 5 | 1,808.6 -> 1,472.4 | -18.6% | 1,050 / 4,224 | Turn 3 独立 `patch` 未带 `check`，Turn 4 多出 1 次 `check test`（仅 `print` 示例） |
| `code_07_add_health_test` | 4 -> 3 | 1,084.6 -> 842.0 | -22.4% | 586 / 2,560 | 3 轮完成 |
| `code_08_fix_config_precedence` | 5 -> 4 | 1,328.4 -> 1,094.6 | -17.6% | 749 / 3,456 | 跨文件修复 4 轮完成 |

### 3.2 运维 8 场景：历史三轮池化数据（较早构建）

> 注意：下列数据来自 `ferrite-p0-three-repeats.json`（含 `repeat-1.json`、`repeat-2.json`、`repeat-3.json`），对应早期构建（早于 DSML/独立补丁等后续迭代），最新代码仅复跑了 8 个编程场景。

| 分组 | 样本数（场景×轮次） | 对照组轮数 -> Ferrite 轮数 | 轮数降幅 | 对照组折算输入 -> Ferrite 折算输入 | 折算输入降幅 | 输出降幅 | 成功率 |
|---|---|---|---|---|---|---|---|
| 全部运维（含 Nginx） | 24 | 106 -> 78 | **-26.4%** | 63,088.4 -> 24,107.0 | **-61.8%** | -63.5% | 24/24 vs 24/24 |
| 去掉 `ops_01_nginx_502` | 21 | 77 -> 69 | **-10.4%** | 23,684.6 -> 18,011.6 | **-24.0%** | -52.9% | 21/21 vs 21/21 |

`repeat-1` 逐场景明细（对照排查重点）：
- `ops_01_nginx_502`：11 -> 3 轮，折算输入 14,864.4 -> 1,993.4（Nginx 大日志文件对 Token 总降幅贡献最大）。
- `ops_04_service_override`：3 -> **7 轮**（三轮为 7/5/5 轮，高于对照组 3 轮），第 1 轮先尝试不存在的 `systemctl` 报错后，又分多轮逐个探测目录、drop-in 与 env 文件。
- `ops_07_release_mismatch`：3 -> **4 轮**（三轮为 4/4/5 轮），Turn 2 生成 `for f in deploy/nodes/*.ini; do echo "== $f"; cat "$f"; done` 因 `for` 关键字未在 `SafetyClassifier` R0 白名单内，触发 `BR:R:risk_R2@1` 被拦，被迫 Turn 3 改写为 `grep -H . deploy/nodes/*.ini`。
- `ops_08_windows_service_export`：4 -> 4 轮（Turn 1 空/解析失败后 Turn 2 先 `ls`，Turn 3 才批量读取 CSV/XML）。

---

## 4. 剩余缺口根因分析

1. **系统前缀体积过高拖累 Token 降幅（编程 -24.1% vs -40% 线）**：
   - 当前 `crates/fe-ctx/src/lib.rs` 中 `default_system_prefix()` 约 3.4 KB（~900 tokens）。每轮至少有 ~640 tokens 命中缓存，但首个 900 tokens 全额未命中，且每新建任务均有 ~256 tokens 缓存尾缀未命中，28 轮合计仅前缀部分就消耗了大量 `eff_input_tokens`；在 `code_03` / `code_05` / `code_07` 等 3 轮短任务上，系统前缀占比超过 70%。
2. **`code_06_empty_aggregation` 多出第 4 轮独立 `check`**：
   - 该场景目标文本未显式给出验证命令，模型 Turn 3 `patch catalog.py` 未附带 `check=test cmd=...`，而是在 Turn 4 单独发了一条 `check test cmd=python3 -c "..."`。
3. **运维组轮数降幅不足（-26.4% vs -50% 线）**：
   - `ops_04` 分多批探测而非一次性列出/读取；`ops_07` Turn 2 因 `for` 循环被 R2 拦截多浪费 1 轮；`ops_08` 先试探再批量读取。此外需用最新构建重新跑通全量 16 场景。
4. **P4–P6 真实环境实测缺口**：
   - 已有 `phase4_verify.py` / `phase5_verify.py` / `phase6_verify.py` mock 验证脚本，但真实 SSH/WinRM 远程设备、Windows/macOS 24h 资源回收与重启恢复、真实内核隔离（namespace/Landlock/seccomp）、IM 审批与真实桌面/浏览器 GUI 仍待专项环境实测留档。

---

## 5. 仓库外历史报告索引

路径前缀：`D:\OpenAI\Codex\home\visualizations\2026\12\10\01a25f18-bd13-7e93-88f0-da0f0c4f12ad\`

| 文件 | 用途 |
|---|---|
| `ferrite-deepseek-flash-p0.json` | 早期全量 16 场景基线与 Ferrite 初始对比（含空转/格式问题诊断） |
| `fixed-full.json` | 初版修复后全量 16 场景对比 |
| `repeat-1.json` / `repeat-2.json` / `repeat-3.json` | 16 场景连续三次复跑原始结果 |
| `ferrite-p0-three-repeats.json` | 三次复跑汇总（含/不含 Nginx 分组统计、42 轮空转诊断） |
| `dsml-code-retest.json` / `ferrite-dsml-code-comparison.json` | DeepSeek DSML 适配器修复后对比 |
| `python-check-retest.json` / `ferrite-python-check-comparison.json` | 多行 Python `check` 路由修复后对比 |
| `tool-result-retest.json` / `tool-result-final.json` / `ferrite-tool-result-comparison.json` | `<tool_result>` 标记拦截修复后对比 |
| `read-keep-retest.json` / `ferrite-read-keep-comparison.json` | 独立 `read @keep` 兼容修复后对比 |
| `read-summary-retest.json` / `read-summary-final.json` / `ferrite-read-summary-comparison.json` | 读取摘要与文件版本表优化后对比 |
| `standalone-patch-retest.json` / `ferrite-standalone-patch-comparison.json` | **当前最新**独立 `patch` 约束后 8 场景编程对比 |
