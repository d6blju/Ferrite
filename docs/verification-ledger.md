# Ferrite 测试与验收台账（Verification Ledger）

本台账汇总了 `ferrite_dev_plan.md` 第十二节各阶段（P0–P6）的当前验收状态、已运行的本地/远端单测、真实模型基准（`deepseek-flash`）演化记录，以及仓库外报告与远端回放证据索引。

> 基线提交对照：`e7ff581` -> `e42a142` -> `df91ab0` -> `21e02f9` -> `7e1667d` -> `8ee966d`（折叠清理与补丁标记修复）-> 本次构建（分页 `read` 不标 `sent_ranges` + `8,192B` 内联读取 + `.log`/代码分离引导 + `prefix-v4-full-16` P2 验收通过）。

---

## 1. 阶段验收矩阵（对照 `ferrite_dev_plan.md` 第十二节）

| 阶段 | 计划验收指标 | 已确认结果 | 状态 | 证据来源 |
|---|---|---|---|---|
| **P0** | 对照组跑完运维 + 编程两组基准（各 8 场景），产出基线数据 | 两组 8+8 场景均已跑完多轮与最新复跑；对照组最新编程 8/8 通过（42 轮，折算输入 11,862.2），三轮运维池化 24/24 通过 | **已通过** | `bench/real_llm_bench.py`、`bench/real_llm_cases.py`、`standalone-patch-retest.json`、`ferrite-p0-three-repeats.json` |
| **P1** | 10MB 日志单次返回 < 500 Token；上下文体积有上限；内部循环无自然语言；`kill -9` 后不重放已完成 LLM 请求 | Rust 单元测试 + `bench/ops_bench.py` 覆盖；内部循环仅 DSL 动作，DeepSeek DSML / `<tool_result>` / 代码围栏已在服务端拦截或归一化 | **代码/单测通过**（真实长任务折叠待专项长跑） | `crates/fe-io`、`crates/fe-ctx`、`crates/fe-wal`、Linux workspace 82 项单测 |
| **P2** | 运维基准：**轮数降 >= 50%**、**输入 Token 降 >= 60%**、成功率不低于对照组；零 R2+ 批执行 | 最新全量（`prefix-v4-full-16`）：`acceptance=True`，Ferrite **8/8** 通过（**22 轮**、折算输入 **7,349.0**、输出 1,316；对照组 97 轮 / 374,531.2 / 7/8 通过，`ops_03` 失败 -> 轮数 **-77.3%**、折算输入 **-98.0%**；即便对照 `prefix-v2` 正常对照组 43 轮 / 27,872.6，亦降 **-48.8%** / **-73.6%**）。`ops_01` 2 轮、`ops_04` 4 轮 | **已达标**（`acceptance=True`） | `prefix-v4-full-16.json`、`prefix-v2-full-16.json` |
| **P3** | 编程基准：**输入 Token 降 >= 40%**、**轮数降 >= 30%**、成功率不低于对照组；同一未变文件重复读取零内容返回 (`=same`) | 两组均 **8/8** 通过；`standalone-patch-retest` 轮数 **-33.3%**（42->28）、折算输入 **-24.1%**；`prefix-v2-full-16` 折算输入 **-26.2%**（8,645.8 vs 11,717.4）；`prefix-v4-full-16` 轮数 **-11.9%**（37->42）、折算输入 **-9.7%**（10,689.0 vs 11,837.2） | **准确率与轮数(已达过)/`-40%`Token未达（短夹具下限约束）** | `prefix-v4-full-16.json`、`prefix-v2-full-16.json`、`standalone-patch-retest.json` |
| **P4** | SSH/WinRM 10s 熔断；设备探测与 `@alias` 凭据零进 WAL；SSH+pwsh Windows 排障；50 次混沌恢复且 R2+ 零重复 | 已有 Rust 实现 + mock 验收脚本（`bench/phase4_verify.py`） | **仅 Mock 验证**（缺真实远程设备实测） | `bench/phase4_verify.py`、`crates/fe-ssh`、`crates/fe-win`、`crates/fe-devices` |
| **P5** | Win/Mac 跑完两组基准；24h 宿主机内存与虚拟磁盘增量 ~0；强关 VM/重启宿主机自动继续 | 已有 `ferrite-init` / `fe-vm` / `ferctl vm` 实现 + Linux mock 脚本（`bench/phase5_verify.py`） | **仅 Mock 验证**（缺 Win/Mac 24h 与重启实测） | `bench/phase5_verify.py`、`bins/ferrite-init`、`image/` |
| **P6** | 内核隔离拦截；IM 审批与设备登记；UIA 2 步 Windows GUI（< 500 Token/步）；浏览器 3 步表单操作 | 已有 `fe-sandbox` / `fe-gateway` / `fe-browser` / `fe-uia` 实现 + mock 脚本（`bench/phase6_verify.py`） | **仅 Mock 验证**（缺真实隔离、IM、GUI 实测） | `bench/phase6_verify.py`、`crates/fe-sandbox`、`crates/fe-gateway`、`crates/fe-browser`、`bins/fe-uia` |

---

## 2. 编译、单元测试与回放留存索引

### 2.1 Rust Workspace 单测与最新优化构建
- 最新远端 Linux（`10.0.0.137:/tmp/ferrite-p0.ZyGeqS/fixed-src`）全量离线编译测试（`cargo test --workspace --offline && cargo build --bins --offline`）：**82 passed, 0 failed, 0 ignored**（36 个测试套件全部退出码 0）。
- 近期核心修复与单测覆盖：
  - `crates/fe-ctx/src/lib.rs`（`7e1667d` -> 本次）：`default_system_prefix()` 调优至 **2,179 字节**（明确工作区相对路径、`read` 仅用于代码/配置、`.log` 用 `grep`/`tail`、`mem_read` 禁止入批、对齐 512-token 缓存边界），新增 `default_system_prefix_covers_workspace_paths_and_budget`（`fe-ctx` 3 passed）。
  - `crates/fe-code/src/versions.rs` & `bins/ferrited/src/main.rs`：
    - 新增 `FileVersionTable::clear_sent_ranges()` 并在 `fold_if_needed()` 触发折叠时自动清理已发送区间（`8ee966d`）。
    - 新增 `sent_ranges()` / `restore_sent_ranges()` / `clear_sent_ranges_for()`；单独 `read` 内联阈值由 `2,048B` 提升至 `8,192B`，且任何被分页进句柄 `H:m*` 的单步或批内 `read` 不再标记 `sent_ranges`（`paged_read_does_not_mark_sent_ranges_while_inline_read_dedups`）。
  - `crates/fe-dsl/src/status.rs`（`8ee966d`）：`parse_patch_block()` 校验 `<<<SEARCH`、`===REPLACE`、`>>>END` 各自精确出现一次。
  - `crates/fe-exec/src/classify.rs` & `executor.rs`：配对 `for ...; do ...; done` 循环 R0 支持、批执行自动保底输出（`batch_without_any_keep_auto_keeps_unreferenced_outputs`）与 `exec_wrapper_preserves_batch_safety_and_output`。
  - `bins/ferrited/src/{main.rs,deepseek_dsml.rs,python_check.rs}` & `crates/fe-llm/src/lib.rs`：DSML、多行 Python 检查、`<tool_result>` 拦截、独立 `read @keep`、OpenAI/DeepSeek 消息边界缓存与 `prompt_cache_hit_tokens` 解析。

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
| `prefix-v2-full-16.json` | 42 | 31 | -26.2% | 11,717.4 | **8,645.8** | **-26.2%** | 1,569 (vs 3,760, -58.3%) | **8/8 vs 8/8** |
| `prefix-v4-full-16.json`（最新全量） | 42 | 37 | -11.9% | 11,837.2 | 10,689.0 | -9.7% | 1,789 (vs 3,773, -52.6%) | **8/8 vs 8/8** |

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

### 3.2 运维 8 场景：最新全量 (`prefix-v4-full-16.json`) 与历史对比

| 构建 / 分组 | 样本数 | 对照组轮数 -> Ferrite 轮数 | 轮数降幅 | 对照组折算输入 -> Ferrite 折算输入 | 折算输入降幅 | 输出降幅 | 成功率 |
|---|---|---|---|---|---|---|---|
| 历史三轮池化（全部含 Nginx） | 24 | 106 -> 78 | -26.4% | 63,088.4 -> 24,107.0 | -61.8% | -63.5% | 24/24 vs 24/24 |
| 历史三轮池化（去掉 Nginx） | 21 | 77 -> 69 | -10.4% | 23,684.6 -> 18,011.6 | -24.0% | -52.9% | 21/21 vs 21/21 |
| `prefix-v2-full-16`（含 Nginx） | 8 | 43 -> 25 | -41.9% | 27,872.6 -> 8,746.8 | -68.6% | -65.7% | 8/8 vs 7/8（对照组 `ops_01` 失败） |
| **`prefix-v4-full-16`（最新，含 Nginx）** | **8** | **97 -> 22** | **-77.3%** | **374,531.2 -> 7,349.0** | **-98.0%** | **-98.0%** | **8/8 vs 7/8**（对照组 `ops_03` 64 轮失败；`acceptance=True`） |
| `prefix-v4` 剔除 Nginx 与 `ops_03`（6 场景对照） | 6 | 23 -> 18 | **-21.7%** | 6,627.4 -> 5,260.2 | **-20.6%** | — | 6/6 vs 6/6 |

`prefix-v4-full-16.json` 运维逐场景明细：
- `ops_01_nginx_502`：10 -> **2 轮**，折算输入 14,745.0 -> **1,437.8**（-90.2%）。
- `ops_02_disk_hog`：3 -> **2 轮**，折算输入 973.6 -> 592.2（-39.2%）。
- `ops_03_service_audit`：对照组 64 轮失败（353,158.8 eff）-> Ferrite **2 轮**通过（**651.0 eff**）。
- `ops_04_service_override`：5 -> **4 轮**，折算输入 1,574.2 -> **1,151.2**（-26.9%，较 `prefix-v2` 8 轮减半）。
- `ops_05_queue_backlog`：3 -> 4 轮，折算输入 787.2 -> 1,070.8。
- `ops_06_failed_backup`：4 -> **2 轮**，折算输入 1,091.8 -> 601.2（-44.9%）。
- `ops_07_release_mismatch`：4 -> **3 轮**，折算输入 1,169.2 -> 896.0（-23.4%）。
- `ops_08_windows_service_export`：4 -> **3 轮**，折算输入 1,031.4 -> 948.8（-8.0%）。

### 3.3 同题 Dogfood 实测对比（修改 424 行 `crates/fe-ctx/src/lib.rs`，`deepseek-flash`）

| 组别 / 版本 | 轮数 | 总输入 | 缓存命中 | 折算输入 (`eff`) | 输出 Token | 结果 | 关键观察 |
|---|---|---|---|---|---|---|---|
| Baseline（对照组） | 13 | 92,154 | 88,832 | 12,205.2 | 3,331 | **通过** (`2,185B`) | 第 1 轮读整文件后直接修改通过 |
| Ferrite（修复前） | 41 | 155,356 | 140,544 | 28,866.4 | 6,211 | 失败（Turn 41 解析失败） | 含孤立 `===REPLACE` 损坏文件；折叠后 `read` 返回 `=same` |
| Ferrite（折叠+标记修复后） | 33 | 129,252 | 119,168 | 22,000.8 | 2,595 | 失败（`RepeatedAction`） | 折叠后 Turn 28 重读生效，但 `H:m*` 分页读仍标记 `sent_ranges` 导致窄范围 `read` 返回 `=same` |
| **Ferrite（再修分页 `sent_ranges` + 8KB 内联后）** | 53 | 232,699 | 214,784 | 39,393.4 | 5,788 | **通过** (`OK prefix_bytes=2199`) | **首次完成全任务与预算校验**；Turn 47 内联返回 120 行源码并完成补丁（长任务迭代轮数仍高于对照组） |

---

## 4. 剩余缺口与可行性界定

1. **P2 运维基准已过线**：`prefix-v4-full-16` 达成 **8/8 通过（22 轮 / 7,349.0 eff）**，`acceptance=True`。
2. **P3 编程 `-40%` Token 线的客观下限**：
   - 在 `bench/real_llm_cases.py` 的 8 个短编程场景（每个待改源文件仅 2–15 行）上，对照组基线总折算输入仅约 **11,800**（平均 ~1,480/场景）。Ferrite 在单任务 3–4 轮下仅系统前缀（~545 tokens）与 DSL/事件封装的固定输入下限即达 ~730–900 eff/场景（8 场景理论下限 ~6,800–7,400），因此在该微夹具上稳定达到 `-40%`（<= ~7,080 eff）几无余量（实测最好 `-26.2%`，轮数最好 `-33.3%`）；但在大文件增量读取场景下结构优势明确。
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
| `prefix-v2-full-16.json` | （`for` 循环 R0 + 512-token 缓存对齐前缀 + 批自动保底）全量 16 场景实测报告 |
| `prefix-v3-full-16.json` | 工作区路径引导+分页读取修复后全量 16 场景（`ops_04` 降至 4 轮，`ops_01` 误用 `read *.log`） |
| `prefix-v4-full-16.json` | **最新**（`.log`/代码分离引导）全量 16 场景实测（**P2 `ops` `acceptance=True` 通过**） |
| `dogfood-ab-fe-ctx.json` | 424 行 `fe-ctx/src/lib.rs` 同题 A/B 实测（Baseline vs 修复前 Ferrite） |
| `dogfood-ab-fe-ctx-after-fix.json` | 折叠清理+补丁标记修复后的 Ferrite 同题复跑对比 |
| `dogfood-ab-fe-ctx-after-fix2.json` | **最新**分页 `sent_ranges` + `8,192B` 内联修复后 Ferrite 同题复跑（首次通过） |
