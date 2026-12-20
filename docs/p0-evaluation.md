# P0 公开评测与内部回归

先在公开开发集验证方法。验收看运维、编程各自的通过率和每成功任务的模型费用。历史 16 题、已经分析过轨迹的两道留出题、新增的内置冒烟都属于开发回归。结果与证据索引见[验收台账第 13 节](verification-ledger.md)。

## 组别与计量

| 组 | 实现 | 用途 |
|---|---|---|
| A | 原有整文件读取、覆盖写入和命令工具 | 历史对照，可显式加入 |
| B | 在 A 的循环中加入按行读取、仓库定义索引、搜索、唯一匹配替换、长输出裁剪和历史压缩 | 增强型内部对照 |
| C | Ferrite 原生函数调用 | 默认候选 |
| C1 | 原生函数调用，独立本地命令同步执行 | 调度消融 |
| C2 | 原生函数调用，符合条件的命令等 2 秒后转后台 | 调度消融 |
| D | Ferrite 文本 DSL | 冻结，只做历史复核和兼容回放 |

2026-12-14 起，日常计划默认 `--arms BC`。新增模型适配和提示词优化集中在原生函数调用。文本 DSL 和 DSML 不再做专项优化，内部指令、批执行、风险守卫和旧回放继续保留。需要复现旧计划时显式传入 `--arms BCD`。调度消融使用 `--arms B,C1,C2`，每次轮换顺序，C1 与 C2 共用同一二进制、工具说明、上下文、重复终止规则和风险分类。C2 固定 2 秒，日常 C 采用[运行时默认等待期](dsl-spec.md)。

B 的索引用正则提取常见定义，默认读 120 行，结果最长 8,192 字符。历史超过 32,768 字符时尝试压到 20,480 字符，保留最近交互。尚未接入独立第三方 Agent，不能据此推算相对成熟产品的收益。

2026-12-20 起统一为非思考、温度 0、最多 64 轮、B 与 C 单次输出上限统一 4,096 Token，且 A/B 与原生 C 均启用 `tool_choice="required"`（D 解析文本，冻结仅作历史回放）。连续相同动作第 3 次执行前终止，已产生的请求计费。每题每组至少 3 次，按题和重复序号轮换组别顺序。工具说明、系统提示和上下文策略也有差别，C 与 D 的差异不能全归因于序列化格式。

按请求实际用量累计。若输入为 P、其中命中 H、输出 O，估算美元为 `((P-H) × 未命中单价 + H × 命中单价 + O × 输出单价) / 1,000,000`。本次用 [DeepSeek 公开价格表](https://api-docs.deepseek.com/quick_start/pricing) 的标准档作为固定比较口径，依次为 0.15、0.003、0.60。价格变更须另存计划。这里不含机器、镜像、评测器和服务端折扣。旧报告的 0.1 缓存权重仅用于旧的输入诊断指标。

单位成功费用为组内全部尝试的总费用除以通过次数，零通过时为 null。报告包含各组总轮数、单次轮数、耗时与费用的中位数和范围、P95 耗时、输入、命中和输出。共同通过子集仅供诊断。缺少评分、重复任务、计量越界或混用计划会阻止出报告。模型报告完成和评分通过必须同时成立。

## 下载与冻结

使用 Python 3.11 以上。以下示例从仓库根目录运行，使用 Bash。原始目录和回执均留在 Git 忽略的 `bench/.local-p0/`。命令拒绝覆盖已有输出。已有冻结清单直接从 verify 开始，切勿根据成绩重抽样。

```bash
p=bench/.local-p0/catalogs
python3 -B bench/fetch_catalogs.py --out "$p"
python3 -B bench/public_tasks.py freeze --swe "$p/swe.jsonl" --swe-suite lite \
  --swe-revision b0dde1093fe417d83b7184254edf8199c1f0dff5 \
  --terminal "$p/terminal.jsonl" --terminal-revision 2fd12b88aafdd04a52c298e3940bcb189f9766d6 \
  --terminal-category system-administration --terminal-category file-operations \
  --seed ferrite-public-v1 --counts 6,2,2 --out "$p/tasks.lock"
```

[SWE-bench Lite](https://huggingface.co/datasets/SWE-bench/SWE-bench_Lite) 取 300 条 test 元数据，检查响应版本、分页完整性，只落盘题目、ID、仓库和起点提交。[Terminal-Bench 2](https://github.com/harbor-framework/terminal-bench-2) 从固定提交校验元数据 blob，89 条中选系统管理和文件操作类作为运维代理。它们不足以代表长时间故障恢复、真实多设备或全部运维工作。

按每个数据源分别取开发 6、验证 2、测试 2。锁的预期 SHA-256 存于下方，须独立于待核验文件保管。上游版本变更时使用保留的导出重放。锁绑定题目与分组，正式执行前还需另存二进制、镜像、评测器和中继版本指纹。

```bash
p=bench/.local-p0/catalogs
sha=6723b1d528aa421fa3b417509a4762ac8dcc4e25cc4a592fa1ec6e8890ca6aa0
catalog=(--swe "$p/swe.jsonl" --terminal "$p/terminal.jsonl" --lock "$p/tasks.lock" --sha256 "$sha")
python3 -B bench/public_tasks.py verify "${catalog[@]}"
python3 -B bench/p0_public.py plan "${catalog[@]}" --split dev --build p0-20261220-bc \
  --arms BC --rates 0.15 0.003 0.60 --out "$p/dev-bc-20261220.plan"
```

上面的 `p0-20261220-bc` 开发计划（输出上限 4,096）共 72 次，指纹为 `bb8612275db7e21687fd9b6595d080b4e990fe5d89363d592ae77dd2a7e0e912`。旧版 `p0-20261214-bc`（输出上限 1,024，文件 `dev-bc.plan`，指纹 `a00edc4b178e6665a83454adebdc78f122c3a4bc5aceefac4590f40d9cfa47f9`）及历史 BCD 计划（共 108 次，指纹 `feffbb244fa50a033fa384a361c394e0f7925607253ace3588ea2265d7d5c00a`）仅保留用于复核历史回执，严禁与新构建混用。生成计划不会调用模型。验证和测试只发汇总，逐项回执、题目、预测补丁和评测器日志放在受控评分端。查看过详细失败轨迹的题转入开发用途，之后换新留出集。

## 执行与判分边界

`p0_public.py` 负责发单、运行单次任务、导出预测、接收外部判分。它不负责创建隔离环境或调度官方评测器。先在开发集用干净环境验证完整链路。以下是各边界的命令示例，目录由编排端预先建立。

1. 控制端按 0 起始的计划索引取单。每次仅将一张任务单交给执行环境，控制端保留原件。任务容器内不可见整个题库、解答、隐藏测试或真实 API 凭据。

```bash
python3 -B bench/p0_public.py ticket "${catalog[@]}" --split dev --plan "$p/dev-bc-20261220.plan" \
  --index 0 --out "$job/ticket.json"
```

2. 在一次性的 Linux 任务环境内启动 worker。只允许访问受限的推理中继。模型可执行命令，不能在开发机或真实仓库直接运行。每个组、每次重复都要重建初始状态。SWE 需在指定提交的干净仓库根目录启动，worker 将新增、删除和修改打成 Git 补丁。Terminal 需使用该题独立环境与正确工作目录，并保留执行后的环境供外部验证。独立保存中继的计量，逐次核对。

```bash
python3 -B /opt/runner/p0_public.py worker --ticket /in/ticket.json --workspace "$workspace" \
  --relay http://127.0.0.1:8080/v1 --bin-dir /opt/bin --out /out/attempt.json
```

3. 从执行环境取回 attempt，交由独立评测端处理。SWE 先导出预测行，同一组、同一重复的行合并后交给 [SWE-bench 官方评测器](https://www.swebench.com/SWE-bench/guides/evaluation/)。只认对应实例的 resolved、unresolved 和 empty patch 结果，评测出错或冲突时中止。Terminal 不执行 prediction，由 [Harbor](https://harborframework.com/docs/run-jobs) 运行该题验证器，当前只接受独立生成的二值 reward.txt。每次须使用属于本次执行的新结果，文件自身不能证明来源。

```bash
python3 -B bench/p0_public.py prediction --ticket "$job/ticket.json" \
  --attempt "$job/attempt.json" --out "$job/row.jsonl"
# 先在外部评测端生成本次的 result，再写入可计分回执
python3 -B bench/p0_public.py grade --plan "$p/dev-bc-20261220.plan" --ticket "$job/ticket.json" \
  --attempt "$job/attempt.json" --result "$result" --out "$receipts/$index.json"
python3 -B bench/p0_eval.py score --plan "$p/dev-bc-20261220.plan" --records "$receipts"/*.json \
  --report "$run/report.json"
```

## 内部冒烟

在隔离开发环境下使用仅能访问中继的占位凭据。真实密钥只在外部中继。此入口只跑内置任务，无需下载题集。旧版 `real_llm_bench.py` 仍固定 DSL 和整文件读取对照，避免改变历史测量口径。

```bash
DEEPSEEK_API_KEY=relay-placeholder python3 -B bench/p0_eval.py smoke \
  --base-url http://127.0.0.1:8080/v1 --bin-dir /opt/bin --model deepseek-flash \
  --build p0-20261220-bc --arms BC --rates 0.15 0.003 0.60 --repeats 3 \
  --scenario ops_05_queue_backlog --scenario code_04_add_pagination --report "$run/smoke.json"
```

带可信复现脚本的缺陷修复可另启[复现与回归门禁](dsl-spec.md)。这两道内置冒烟没有启用该门禁。公开题的隐藏验证结果不能作为反复调试反馈。

Oracle 的外部运行器在报告中补充 `mode`、`upstream_models`、`thinking`。在顺序执行且中继逐次输出 `usage <model> <usage-json>` 的前提下，可用下列命令复核报告、模型、尝试顺序、请求数、每次尝试的输入、缓存和输出。先确认日志完整，再引用成绩。

```bash
python3 -B bench/audit_smoke.py --report "$run/smoke.json" --relay-log "$run/relay.log"
```

## 开发阶段的动作诊断

新构建的 `ferctl timeline <task_id> --json` 输出按 WAL 序号排列的事件数组，默认文本输出保留。原始数组可能包含源码、工具参数和输出，只在隔离执行端处理。开发任务与冒烟报告只留动作类别、结果类别及每次回复的实际输入、缓存命中和输出。验证集、冻结测试集不生成逐轮记录。正确执行公开测试时，始终由控制端生成原始任务单，不接受执行器提供的分组信息。

每条付费响应只算一轮。B 的首个函数为本轮动作，其他函数不会增加轮数。C 和 D 以时间线中的请求和响应配对，附带验证的补丁计为一个 `patch_check`。模型请求可能涉及多项工作，例如 shell 同时定位源码和测试，分类不代表语义上只做了一件事。按动作列出的输入费用包含当轮完整上下文，不能全部归因于工具自身。

- `rejected` 表示没有可执行调用。`no_step` 表示识别到请求的类型，但没有相应执行记录。两者均不能仅凭分类推断具体参数错误。
- `blocked` 来自批次的风险拦截标记。批次中排在拦截点之前的步骤可能已经执行。
- `check_required` 表示提交时仍欠一次成功检查。提交被拒绝时费用照计。单次检查未通过可能是正常的缺陷复现，不应自动计作浪费。
- 仅在诊断中查看每轮数据。动作和 Token 明细必须同时与任务合计、顺序中继日志一致。新旧记录不能在一次矩阵里混用。旧报告仍可按整次尝试复核。

开发集控制端可调用 `p0_receipt.issue` 在启动前绑定原始任务单、环境、评分器和唯一运行编号。外部评分后用 `seal` 绑定本次尝试和验证文件，最后用 `grade` 核对并出具回执。该 API 仅限 dev。它能检测封存后替换和跨组错配。哈希无法鉴定签发人，也无法发现封存之前拿错了内容完全相同的奖励文件。控制端须单独保管原件，为每次运行建立新目录。

### 公开开发题的回执复核

`audit_public.py` 仅处理 Terminal-Bench 开发试跑，按冻结清单重建任务单，核对每个运行编号、环境、评分器、输入指纹、封存回执和数字中继日志。测试项全部通过且模型完成提交才计成功。正常结束的尝试须有逐轮动作记录。达到模型时限时，控制端保留当时可提交的文件，并以已收到的中继用量计费。超时尝试缺少完整动作轨迹，不能倒推其具体动作。无回执或缺计量时，整组不出成绩。

```bash
python3 -B bench/audit_public.py --root bench/.local-p0/pilot120/pilot/measured \
  --catalogs bench/.local-p0/catalogs \
  --sha256 6723b1d528aa421fa3b417509a4762ac8dcc4e25cc4a592fa1ec6e8890ca6aa0 \
  --out bench/.local-p0/pilot120/audit.json
```

该命令不会调用模型。运行环境与正式测量的差异见[验收台账](verification-ledger.md)。

### 120 秒长命令复跑

采用与第 15 节相同的开发题、模型、命令上限、并发数与评分器。Oracle 上的 `p0-20261213-jobs/pilot/jobs.py` 调用 `runner/pilot_unit.py`，在独立开发任务中使用 [Progress](../bench/p0_progress.py) 每 250 毫秒观察目标文件。只读取非符号链接、大小不超过 1 MiB 且读取期间文件大小和修改时间未变化的普通文件。最近一份非空快照若存在，由控制端私有目录保管。仅按结束时实际存在的文件评分，不用历史版本补交。观察到的修改次数只表示采样时内容不同，不是完整写入日志。执行环境若被强制销毁，尚未回传的内存快照无法保证保留。

中继记录每次请求的时间及首个工具类别，不保存原始参数。达到 120 秒时可能只取得请求类别和用量，不一定能看到命令结果。由此无法仅凭相同的工具名证明模型重发了相同命令。动作时间线按步骤编号匹配开始与结束，异步退出码计入发起命令的那轮。

```bash
python3 -B bench/audit_public.py --root bench/.local-p0/jobs120 \
  --catalogs bench/.local-p0/catalogs \
  --sha256 6723b1d528aa421fa3b417509a4762ac8dcc4e25cc4a592fa1ec6e8890ca6aa0 \
  --out bench/.local-p0/jobs120-audit.json
```
