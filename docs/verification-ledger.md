# Ferrite 测试与验收台账（Verification Ledger）

本台账汇总了 `ferrite_dev_plan.md` 第十二节各阶段（P0–P6）的当前验收状态、已运行的本地/远端单测、真实模型基准（`deepseek-flash`）演化记录，以及仓库外报告与远端回放证据索引。

> 基线提交对照：`e7ff581`（Phase 1–6 核心实现与 mock 验收脚本）-> `e42a142`（P2/P3 真实模型适配修复、基准脚本与台账收口）-> `df91ab0`（`for` 循环 R0 支持与首版前缀压缩）-> 本次构建（`fe-ctx` 512-token 缓存对齐前缀 + `fe-exec` 批输出自动保底 + `prefix-v2-full-16` 全量 16 场景实测）。

---

## 1. 阶段验收矩阵（对照 `ferrite_dev_plan.md` 第十二节）

| 阶段 | 计划验收指标 | 已确认结果 | 状态 | 证据来源 |
|---|---|---|---|---|
| **P0** | 对照组跑完运维 + 编程两组基准（各 8 场景），产出基线数据 | 两组 8+8 场景均已跑完多轮与最新复跑；对照组最新编程 8/8 通过（42 轮，折算输入 11,862.2），三轮运维池化 24/24 通过 | **已通过** | `bench/real_llm_bench.py`、`bench/real_llm_cases.py`、`standalone-patch-retest.json`、`ferrite-p0-three-repeats.json` |
| **P1** | 10MB 日志单次返回 < 500 Token；上下文体积有上限；内部循环无自然语言；`kill -9` 后不重放已完成 LLM 请求 | Rust 单元测试 + `bench/ops_bench.py` 覆盖；内部循环仅 DSL 动作，DeepSeek DSML / `<tool_result>` / 代码围栏已在服务端拦截或归一化 | **代码/单测通过**（真实长任务折叠待专项长跑） | `crates/fe-io`、`crates/fe-ctx`、`crates/fe-wal`、Linux workspace 78 项单测 |
| **P2** | 运维基准：**轮数降 >= 50%**、**输入 Token 降 >= 60%**、成功率不低于对照组；零 R2+ 批执行 | 最新全量（`prefix-v2-full-16`）：Ferrite **8/8** 通过（对照组 7/8，`ops_01` 失败）；折算输入 **27,872.6 -> 8,746.8（-68.6%，达标）**、轮数 **43 -> 25（-41.9%，距 50% 差 3–4 轮）**、输出 **-65.7%**；去掉 Nginx 后折算输入 **-18.7%**、轮数 **-18.5%** | **Token 与成功率达标 / 轮数接近达标** | `prefix-v2-full-16.json`、`ferrite-p0-three-repeats.json` |
| **P3** | 编程基准：**输入 Token 降 >= 40%**、**轮数降 >= 30%**、成功率不低于对照组；同一未变文件重复读取零内容返回 (`=same`) | 最新全量（`prefix-v2-full-16`）：两组 **8/8** 通过；折算输入 **11,717.4 -> 8,645.8（-26.2%，低于 40% 线）**、轮数 **42 -> 31（-26.2%；此前 `standalone-patch-retest` 为 -33.3%）**、输出 **-58.3%** | **准确率达标 / Token 未达标** | `prefix-v2-full-16.json`、`standalone-patch-retest.json` |
| **P4** | SSH/WinRM 10s 熔断；设备探测与 `@alias` 凭据零进 WAL；SSH+pwsh Windows 排障；50 次混沌恢复且 R2+ 零重复 | 已有 Rust 实现 + mock 验收脚本（`bench/phase4_verify.py`） | **仅 Mock 验证**（缺真实远程设备实测） | `bench/phase4_verify.py`、`crates/fe-ssh`、`crates/fe-win`、`crates/fe-devices` |
| **P5** | Win/Mac 跑完两组基准；24h 宿主机内存与虚拟磁盘增量 ~0；强关 VM/重启宿主机自动继续 | 已有 `ferrite-init` / `fe-vm` / `ferctl vm` 实现 + Linux mock 脚本（`bench/phase5_verify.py`） | **仅 Mock 验证**（缺 Win/Mac 24h 与重启实测） | `bench/phase5_verify.py`、`bins/ferrite-init`、`image/` |
| **P6** | 内核隔离拦截；IM 审批与设备登记；UIA 2 步 Windows GUI（< 500 Token/步）；浏览器 3 步表单操作 | 已有 `fe-sandbox` / `fe-gateway` / `fe-browser` / `fe-uia` 实现 + mock 脚本（`bench/phase6_verify.py`） | **仅 Mock 验证**（缺真实隔离、IM、GUI 实测） | `bench/phase6_verify.py`、`crates/fe-sandbox`、`crates/fe-gateway`、`crates/fe-browser`、`bins/fe-uia` |

---

## 2. 编译、单元测试与回放留存索引

### 2.1 Rust Workspace 单测与最新优化构建
- 最新远端 Linux（`10.0.0.137:/tmp/ferrite-p0.ZyGeqS/fixed-src`）全量编译测试（`cargo test --workspace && cargo build --bins`）：**78 passed, 0 failed, 0 ignored**（36 个测试套件全部退出码 0）。
- 本轮新增优化与覆盖验证：
  - `crates/fe-ctx/src/lib.rs`：`default_system_prefix()` 调优为 **2,101 字节（约 526 est. tokens，较 ~900 tokens 降幅 ~41%，精准对齐 512-token 缓存块边界）**，在 `prefix-v2-full-16` 中使首轮缓存稳定命中 512 tokens（此前多为 640 命中 / ~256 未命中，现降为 ~183 未命中）。
  - `crates/fe-exec/src/classify.rs`：新增配对 `for <ident> in <items>; do <body...>; done` 循环 R0 安全识别（循环体和命令替换仍按原最高风险等级判定，孤立 `done`/未配对循环仍为 R2），在实测中将 `ops_07_release_mismatch` 从 4–5 轮降至 **2 轮**。
  - `crates/fe-exec/src/executor.rs`：新增批执行自动保底输出（当整批未显式标注 `@keep` 且正常结束时，自动保留未被后续 `@N` 引用的步骤输出；若任意步骤标注了 `@keep`，则仍严格仅保留显式 `@keep`），并新增单测 `batch_without_any_keep_auto_keeps_unreferenced_outputs`。
  - 既有近期单测同步通过：
    - `bins/ferrited/src/main.rs`：`source_path_lookup`、`standalone_read_ignores_only_a_separate_trailing_keep`、`tool_result_markup_is_never_an_action`、`repeat_limit_uses_consecutive_parsed_actions`、`normalize_llm_reply_strips_optional_fences`。
    - `bins/ferrited/src/deepseek_dsml.rs`：DeepSeek DSML 单调用解码与非法双补丁/多调用拒绝。
    - `bins/ferrited/src/python_check.rs`：多行 `python3 -c` 脚本路由至 `check test` 及引号/R2/远程拦截校验。
    - `crates/fe-exec/src/executor.rs`：`exec_wrapper_preserves_batch_safety_and_output`、`batch_without_any_keep_auto_keeps_unreferenced_outputs`。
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
| `standalone-patch-retest.json` | 42 | 28 | **-33.3%** | 11,862.2 | 8,998.2 | -24.1% | **1,337** (vs 3,918, -65.9%) | 8/8 vs 8/8 |
| `prefix-v2-full-16.json`（最新全量） | 42 | 31 | -26.2% | 11,717.4 | **8,645.8** | **-26.2%** | 1,569 (vs 3,760, -58.3%) | **8/8 vs 8/8** |

最新快照（`prefix-v2-full-16.json`）编程逐场景明细：

| 场景 | 对照组轮数 -> Ferrite 轮数 | 对照组折算输入 -> Ferrite 折算输入 | 折算输入降幅 | Ferrite 未命中 / 命中 | 备注 |
|---|---|---|---|---|---|
| `code_01_python_bugfix` | 5 -> 3 | 1,522.8 -> 751.2 | **-50.7%** | 572 / 1,792 | 3 轮完成；对比上轮 1,475.4 大降 |
| `code_02_python_cross_file` | 8 -> 4 | 2,255.2 -> 1,227.2 | **-45.6%** | 920 / 3,072 | 4 轮稳定、0 空转 |
| `code_03_rust_bugfix` | 4 -> 3 | 1,109.4 -> 998.8 | -10.0% | 794 / 2,048 | 3 轮完成 |
| `code_04_add_pagination` | 5 -> 4 | 1,367.0 -> 1,090.6 | -20.2% | 873 / 2,176 | Turn 1 先执行搜索而非直接 `read report.py` |
| `code_05_fix_import` | 4 -> 3 | 1,130.2 -> 806.4 | -28.6% | 640 / 1,664 | 3 轮完成 |
| `code_06_empty_aggregation` | 7 -> 6 | 1,792.6 -> 1,699.8 | -5.2% | 1,175 / 5,248 | Turn 1 先搜索、Turn 3 命中 `=same` 浪费 1 轮 |
| `code_07_add_health_test` | 4 -> 4 | 1,084.6 -> 1,032.8 | -4.8% | 764 / 2,688 | Turn 1 先搜索而非直接 `read` |
| `code_08_fix_config_precedence` | 5 -> 4 | 1,455.6 -> 1,039.0 | -28.6% | 783 / 2,560 | 跨文件修复 4 轮完成 |

### 3.2 运维 8 场景：最新全量 (`prefix-v2-full-16.json`) 与历史三轮对比

| 构建 / 分组 | 样本数 | 对照组轮数 -> Ferrite 轮数 | 轮数降幅 | 对照组折算输入 -> Ferrite 折算输入 | 折算输入降幅 | 输出降幅 | 成功率 |
|---|---|---|---|---|---|---|---|
| 历史三轮池化（全部含 Nginx） | 24 | 106 -> 78 | -26.4% | 63,088.4 -> 24,107.0 | -61.8% | -63.5% | 24/24 vs 24/24 |
| 历史三轮池化（去掉 Nginx） | 21 | 77 -> 69 | -10.4% | 23,684.6 -> 18,011.6 | -24.0% | -52.9% | 21/21 vs 21/21 |
| **最新全量（全部含 Nginx）** | **8** | **43 -> 25** | **-41.9%** | **27,872.6 -> 8,746.8** | **-68.6%** | **-65.7%** | **8/8 vs 7/8**（对照组 `ops_01` 失败） |
| **最新全量（去掉 Nginx）** | **7** | **27 -> 22** | **-18.5%** | **7,950.2 -> 6,462.6** | **-18.7%** | **-48.1%** | **7/7 vs 7/7** |

`prefix-v2-full-16.json` 运维逐场景明细：
- `ops_01_nginx_502`：16 -> **3 轮**（对照组失败，Ferrite 通过），折算输入 19,922.4 -> 2,284.2（-88.5%）。
- `ops_02_disk_hog`：4 -> **2 轮**，折算输入 1,086.0 -> 515.2（-52.6%）。
- `ops_03_service_audit`：4 -> **2 轮**，折算输入 1,573.4 -> 663.2（-57.8%）。
- `ops_04_service_override`：4 -> **8 轮**，折算输入 1,144.4 -> 2,512.0（+119.5%）。Turn 1 仍先尝试 `systemctl` 报错、Turn 2 查 `/etc/systemd/system/`，之后又分 5 批逐步读文件（单场景多耗 4–5 轮）。
- `ops_05_queue_backlog`：3 -> 3 轮，折算输入 805.2 -> 765.0（-5.0%）。
- `ops_06_failed_backup`：5 -> **2 轮**，折算输入 1,388.2 -> 531.2（-61.7%）。
- `ops_07_release_mismatch`：3 -> **2 轮**，折算输入 854.6 -> 536.2（-37.3%）——`for` 循环 R0 修复生效。
- `ops_08_windows_service_export`：4 -> **3 轮**，折算输入 1,098.4 -> 939.8（-14.4%）。

---

## 4. 剩余缺口根因分析

1. **P2 运维轮数只差临门一脚（-41.9% vs -50% 线）**：
   - `prefix-v2-full-16` 运维组 **8/8 全部通过且折算输入降 68.6%**（已超过 60% 线），除 `ops_04` 外的其余 7 个场景合计仅 17 轮（相对对照组 39 轮降幅达 **56.4%**）。但 `ops_04_service_override` 单独耗时 **8 轮 / 2,512 eff tokens**（Turn 1–2 先查 `systemctl` 和 `/etc/systemd/system/`，之后逐层探测相对路径），若压到 3–4 轮即可使整体运维轮数降幅稳定突破 50%。
2. **P3 编程 Token 降幅尚未达标（-26.2% vs -40% 线）**：
   - 系统前缀已压至 ~526 tokens 且首轮缓存命中率提升（`code_01` -50.7%、`code_02` -45.6%）。但编程短任务基数仅 ~1,080–1,520 eff tokens/场景，前缀与历史框架在 3–4 轮中的固定开销仍占比过半；同时 `code_04`、`code_06`、`code_07` 本次 Turn 1 均先发起了无必要搜索/探索（`code_06` 额外命中 `=same` 耗时 6 轮）。
3. **P4–P6 真实环境实测缺口**：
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
| `standalone-patch-retest.json` / `ferrite-standalone-patch-comparison.json` | 独立 `patch` 约束后 8 场景编程对比 |
| `prefix-v2-full-16.json` | **当前最新**（`for` 循环 R0 + 512-token 缓存对齐前缀 + 批自动保底）全量 16 场景实测报告 |
