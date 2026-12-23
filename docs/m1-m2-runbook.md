# M1 / M2 执行记录与运行手册（2026-12-23）

状态：M1 的基础设施和离线验证已完成，真机评测未跑。M2 被环境和凭据卡住，只能给出步骤。

## 1. 现有 Holdout 失败分类（`holdout-bc-20261222-v2.json`，12 次，全部未通过）

数据来自逐轮动作序列。报告里没有保存最终补丁和未通过的断言，所以只能分到"哪种失败"，不能分到"哪条断言"。

| 类型 | 次数 | 特征 | 涉及 |
|---|---|---|---|
| 自认完成但答错 | 8 | 以 `done:ok` 结束，补丁没覆盖隐藏的边界条件 | `holdout_01` 6 次（B、C 各 3），`holdout_02` B 2 次 |
| 被重复守卫终止 | 4 | `repeated`：同一动作或同类动作连续出现 | `holdout_02` C 3 次，B 1 次 |

`holdout_02` 的 C 组有 2 次没有任何编辑：模型反复调用 `probe` 做实验（6 到 7 次），始终没有动手改文件，直到守卫终止。另 1 次是 `patch:no_change` 重复。

结论：没有一次是"找不到文件"。问题在两处：写完补丁后没有把任务里的每条要求逐条验证；卡住时守卫直接终止，没有给模型换方法的机会。

## 2. 本轮新增（M1）

| 项 | 内容 | 默认 |
|---|---|---|
| `--repeat-warn` | 第一次重复动作不执行、不终止，只给模型一条警告。紧接着再重复才终止 | 关 |
| `--done-checklist` | 第一次 `done` 前，要求模型逐条列出任务要求并用证据确认，再 `done` | 关 |
| 臂 `C3` | C + 上面两个开关，用于和 C 做 A/B | - |
| `bench/ops_holdout.py` | 20 道无公开测试的运维题，答案由生成数据算出，每题带诱饵答案 | - |
| `bench/run_ops_holdout.py` | 可续跑的真机运行器，支持 B / C / C3，写入前拒绝覆盖 | - |
| 评分器自测 | 参考答案通过、诱饵失败、漏答失败、数据生成可复现；12 题的答案另用独立代码重算 | - |

两个开关默认关闭，原因：没有真机数据证明它们有收益，不能直接改默认行为。`--done-checklist` 每题多一轮，C3 要证明通过率提高大于成本增加才算成功。

## 3. M1 真机运行（需要 DeepSeek 密钥）

先小规模试跑，确认链路：

```bash
python3 bench/run_ops_holdout.py --suite ops --arms B,C,C3 --repeats 3 --limit-tasks 2 \
  --rates 0.15 0.003 0.60 --build m1-trial --bin-dir target/debug \
  --api-key-file ~/.deepseek-key --report reports/m1-trial.json
```

正式运行（20 道运维题 + 2 道代码题，3 个臂，各 5 次，共 330 次）：

```bash
python3 bench/run_ops_holdout.py --suite all --arms B,C,C3 --repeats 5 \
  --rates 0.15 0.003 0.60 --build m1-20261223 --bin-dir target/debug \
  --api-key-file ~/.deepseek-key --report reports/m1-20261223.json
```

- 中断后加 `--resume` 继续。计划不一致会拒绝续跑。
- 费用估计：旧数据每次约 $0.0005 到 $0.005，330 次约 $0.2 到 $1.5。
- 用非 root 用户运行，密钥只走文件。

M1 验收（来自 `ferrite_dev_plan.md`）：

1. 运维 Holdout（≥ 20 题 × 5 次）C 的通过率显著高于 B，且不低于 B。
2. 记录每成功题费用。
3. C3 与 C 比较：通过率提高，且每成功题费用不升高，才考虑把开关改为默认。

## 4. M2 现状与卡点

测试机 `10.0.0.137` 的实测情况：

| 需要 | 现状 |
|---|---|
| DeepSeek API | 可达（返回 401，说明没带密钥） |
| GitHub、HuggingFace | 不可达，无法下载 Terminal-Bench 2 任务镜像、Harbor、第三方 Agent |
| Harbor、`claude`、`openhands`、`node` | 都没有 |
| 内存 | 31 GB 中已用 28 GB（机器上还跑着 nginx、rocketmq、clickhouse 等） |
| Python | 宿主机 3.6，要用容器里的 3.12 |
| 题目清单 | `bench/.local-p0/catalogs/` 有 12 月 12 日下载的 `terminal.jsonl`、`swe.jsonl`、`tasks.lock` |

所以 M2 不能在这台机器上做完。建议另找一台能上外网、内存空闲的 Linux 机器，按下面的顺序：

1. 安装 Docker、Python 3.12、[Harbor](https://harborframework.com/docs/run-jobs)。
2. 按 `docs/p0-evaluation.md` 的"下载与冻结"一节取 Terminal-Bench 2（固定提交 `2fd12b88aafdd04a52c298e3940bcb189f9766d6`，系统管理和文件操作两类），验证 `tasks.lock`。
3. 先用 B、C 两个臂在开发集（6 题）上每题跑 5 次，验证计量和评分链路。
4. 接入 E 臂：选一个第三方 Agent（例如 Claude Code 或 OpenHands），固定版本、同一模型、同一预算，在同一批题上跑，单独报告。
5. 验证集和冻结集只看汇总，不看轨迹。看过轨迹的题永久转为开发集。

E 臂目前没有适配代码。适配只能在拿到具体 Agent 之后写，现在写出来无法验证。

## 5. 已知缺口

- 失败的 Holdout 试跑不保存最终工作区，下次出现失败时无法看到未通过的断言。要排查，需要让运行器在失败时把工作区快照存下来。
- 运维题的评分只看答案文本里是否有期望值、是否出现诱饵，模型如果在解释里提到诱饵值会被判错。题面已要求"只回答值"。
