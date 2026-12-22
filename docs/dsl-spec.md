# Ferrite DSL 与状态协议规范（定稿 v1）

本文档定义 Ferrite 运行时使用的批程序 DSL、批返回格式、状态行寄存器及原语调用格式。

### 模型调用入口

`ferrited --llm deepseek` 和 `--llm openai` 默认使用原生函数调用（`tool_choice="required"`，默认输出上限 `max_tokens=4096`）。当前分支已屏蔽 `--tool-mode dsl` 以及原生 `batch` DSL 工具（底层 `fe-dsl` 代码暂保留以便回退），统一使用原生函数调用。原生接口支持 `read`、`find`、`outline`、`mem_read`、`probe`、`explore`、`write`、`exec`、`check`、`patch` 和 `done`。参数定义见 [native.rs](../crates/fe-llm/src/native.rs)。

只读查询（`read`、`find`、`outline`、`mem_read`）允许在同一轮原生回复中并行发出（单轮最多 16 个），运行时按顺序自动批处理并按各 `tool_call_id` 逐条回填结果。任何非只读或独立上下文工具（`probe`、`explore`、`write`、`patch`、`exec`、`check`、`done`）每轮仍须单独提交一个完整调用；混合只读与副作用调用或同一轮提交多个副作用调用将被结构化错误拒绝。输出触及 token 上限截断时返回 `E:OUTPUT_LIMIT` 提示拆分或缩小范围，拒绝纯文本无工具回复、未知参数和重复字段。

新增两项互补的只读长任务降噪工具：
- **`probe(script, timeout_s?)`**：在隔离的只读 Python 3 审计钩子沙箱中（禁止写入/修改/删除/建目录/执行子进程/网络/FFI，禁止访问敏感路径，stdin 传脚本不落盘，超时终止进程组，输出上限 256 KiB / 内联 4 KiB）一次性跑完确定性多步过滤、聚合、计数或分支探测，只把精简 stdout 带回主对话。
- **`explore(goal, path?, max_turns?)`**：针对位置或调用链未知的开放式只读探索，拉起独立上下文、独立版本表与临时句柄池的短命子代理（默认 8 轮，上限 10 轮），仅开放只读工具（`read`/`find`/`outline`/`mem_read`/`probe`/严格 `R0` 的 `exec`/`done`，禁止修改与递归 `explore`）。子代理的中间探索轨迹不进入主对话，结束时仅把“相对路径 + 行号 + 关键原文片段 + 结论”回填主上下文；子代理自身的 LLM 请求仍按父任务 `turn` 顺序写入 WAL 以保持中继计费 1:1 对齐。可通过 `--explore-model <model>` 指定更便宜的独立探索模型（默认复用 `--model`）。

函数结果按原调用 ID 回填。`write` 原语用于新建文件（自动创建父目录、写入版本记为 `v1`）或全文件覆写（可选传入 `base` 校验当前版本，版本递增，拒绝无变化写入、越界符号链接及 `.git` 元数据目录写入），与 `patch` 一样计入版本表并触发完成前检查门禁，也支持可选附带 `check`/`cmd`。`find` 支持可选 `path` 子目录/文件范围限定与大文件跳过，`read(sym=...)` 与 `find(kind="def")` 支持 `Class.method` 限定名并在同名多定义时返回 `E:AMBIGUOUS` 候选列表。上下文窗口超出 `--max-event-tokens` 时采用滑动窗口折叠：较早轮次摘要入检查点快照（`CheckpointSnapshot`），保留最近约 40% 预算的完整轮次事件及对应的已读源码区间（`max_event_tokens == 1` 强制全量折叠除外）。批次的步骤只能是 read、find、outline 或 exec，仍按原有守卫和风险规则执行。patch 与 write 单独提交，最后一次相关修改完成后再检查。原生模式在写入后若仍缺成功检查，会在下一轮提示使用 `check`。普通 `exec` 不解除门禁。done.summary 允许非空多行文字，仅作为报告保存。

缺陷修复可同时指定 `--reproduction-program` 和 `--acceptance-program`，指向工作区外两个独立、可信、只读的可执行文件。任务创建前，复现程序退出 1 表示缺陷已复现，退出 0 或异常则拒绝启动。提交时，最新修改先满足运行时检查，再依次要求复现程序和回归程序退出 0。执行目录是工作区，程序需自行加载依赖。恢复任务时校验两程序的路径和文件内容指纹。该选项仅用于有可信复现条件的任务，公开题评分单独在运行器外完成。

---

### 独立本地命令的等待与恢复

独立本地 exec 取声明风险与分类器评估的较高值。R0/R1 在前台等待期后仍在运行时返回 `O:JOB_RUNNING` 和步骤编号。每任务最多挂起一个命令。等待期间最多再请求模型一次，可用 read、find、outline 或 mem_read 查阅信息。可提交 `exec R0 wait` 等待结果。其他动作（包括 done、写入和新批次）在有挂起任务时只收取结果，本轮请求的动作不执行。应根据返回结果重新决定下一步。用完这次机会后，即使动作解析失败，也会先等到命令结束或超时并收取结果，再请求模型。

默认等待期随单条命令超时调整。超时不超过 10 秒时等 2 秒，否则取超时秒数的四分之一向下取整，最短 10 秒、最长 15 秒。默认 60 秒超时对应 15 秒。实验可用 `--sync-exec` 强制前台等待，或用 `--background-after-secs 2` 复测原 2 秒阈值。两参数互斥，均不改变命令超时和风险分类。审计中的 `background` 表示已启动的命令转入后台，不能计为另一次启动。

启用 `--repeat-limit N` 且 N ≥ 2 时，额外检测连续独立本地 exec 的变参循环。命令首个空白分隔词相同，至少两个命令指纹不同，退出状态、输出摘要、前后工作区元数据连续相同，才计入。第 N 次给出 `E:NO_PROGRESS`，第 N+1 次仍无变化则终止。其他动作可打断循环。批次内的步骤不参与计数。

项目可同时指定 `--candidate-path <相对路径> --sample-program <样本程序> --acceptance-program <全量程序>`。两个程序需不同且位于工作区外，数据目录也应位于工作区外。done 通过既有检查与复现门槛后，先将非空、无符号链接、至多 8 MiB 的单文件候选存入数据目录，再运行样本和全量程序。样本失败返回 `E:SAMPLE_FAILED` 并跳过全量。每次验证结束都核对候选内容。快照不自动覆盖工作区。

R2 不进入后台，R3 继续要求审批，批执行仍串行并保留原风险断批。单条命令的超时从启动时计，转后台不延长。Unix 超时时终止命令进程组，将已读到的标准输出和错误输出交给原有输出处理流程。独立命令通过句柄池和 WAL 保留结果。重启后未完成的后台命令标为中断，先检查工作区，不盲目重放。没有实现进程断点续算。

独立本地命令超时后紧接着重复同一命令会返回 `E:RETRY_SKIPPED`，不再启动进程。可先查看部分输出和文件，再决定是否重试。连续第三次重复动作的终止规则仍然生效。仅对简单本地命令忽略词元间空白差异，保留引号、管道、重定向和脚本内部的差异。比较键不参与执行。

## 1. 批程序 DSL（Batch Program DSL）

### 1.1 EBNF 语法

```ebnf
batch_program  := header , NEWLINE , { step_line , NEWLINE } , "R" , [ NEWLINE ] ;
header         := "B:" , header_param , { "," , header_param } ;
header_param   := "max=" , uint | "t=" , duration ;
duration       := uint , ( "ms" | "s" | "m" ) ;

step_line      := step_num , WS , [ target , WS ] , command , { WS , ( guard | "@keep" ) } ;
step_num       := uint ;                            (* 从 1 开始严格递增 *)
target         := "@" , alias ;
alias          := ident ;

command        := ? non-empty shell/primitive command text up to guard or @keep ? ;
output_ref     := "@" , uint ;                      (* 引用先前步骤 N < step_num 的输出 *)

guard          := "?" , guard_cond , ">" , guard_action ;
guard_cond     := "rc!=0"
                | "rc==" , int
                | "empty"
                | "nonempty"
                | "timeout"
                | "match(" , regex_text , ")"
                | "nomatch(" , regex_text , ")"
                | "eq(" , int , ")"
                | "gt(" , int , ")"
                | "lt(" , int , ")"
                | "ne(" , value_text , ")" ;
guard_action   := uint                              (* 跳转到步骤 N *)
                | "R" , [ ":" , tag ]               (* 带可选标签返回模型 *)
                | "X" ;                             (* 中止批程序 *)
tag            := ident ;
```

### 1.2 语义约束

1. 步骤号必须严格递增（`step[i].num > step[i-1].num`）。
2. 命令中的 `@N`（`N` 为无符号整数）只能引用编号小于当前步骤号且确实存在于本批程序中的前序步骤。
3. 跳转目标 `>N` 必须指向本批程序中存在的步骤号，且不允许自跳或向后无限循环（同一批步数受 `max` 限制）。
4. 批程序必须以单独一行的 `R` 结束。
5. 默认行为：未命中任何守卫时顺序执行下一步；出现未预期错误时自动断批返回。

### 1.3 示例

```text
B:max=8,t=30s
1 ls /var/log/nginx                       ?empty>R:no_logs
2 tail -n500 /var/log/nginx/error.log     ?rc!=0>R
3 grep -c upstream_timeout @2             ?eq(0)>R:no_timeout  ?gt(0)>4
4 grep -oE 'upstream: "[^"]+"' @2 |sort|uniq -c  @keep
5 @215 Get-Service backend | % Status      ?ne(Running)>R:backend_down @keep
6 @h42 ss -ltn sport=:8080                 ?empty>R:port_closed @keep
R
```

---

## 2. 批返回格式（Batch Return）

```ebnf
batch_return   := "BR:" , reason , "@" , step_num , "|ok:" , ok_ranges , "|keep:" , keep_list ;
reason         := "done" | "err" | "timeout" | "abort" | ( "R" , [ ":" , tag ] ) ;
ok_ranges      := "none" | range_item , { "," , range_item } ;
range_item     := uint | ( uint , "-" , uint ) ;
keep_list      := "none" | keep_entry , { "," , keep_entry } ;
keep_entry     := step_num , "=" , ( handle_ref | quoted_val ) ;
handle_ref     := "H:" , ident , "(" , uint , "L)" ;
quoted_val     := '"' , { escaped_char } , '"' ;
```

示例：

```text
BR:R:backend_down@5|ok:1-4|keep:4=H:m3(12L),5="Stopped"
```

批内 `read` 按文件版本和行号去重。批次结束后，只有在 `keep` 中完整返回的内联源码才会新增已读范围。仅供后续步骤引用的输出、分页句柄和未返回的结果都不会占用该范围。已读范围属于对应的文件版本，文件更新后可以重新读取相同行号。

---

## 3. 状态行寄存器（State Registers）

检查点快照（②）中状态以紧凑行表示，每行一个寄存器前缀：

| 前缀 | 含义 | 示例 |
|---|---|---|
| `S:` | 任务当前状态、轮数、步号、目标摘要 | `S:Running\|turn=3\|step=5\|goal="diagnose nginx"` |
| `F:` | 已读文件版本表摘要 | `F:src/auth.rs#v4@L40-88,src/main.rs#v1@L1-50` |
| `H:` | 活跃句柄摘要 | `H:m1(120L),m2(10485760B)` |
| `N:` | 固化剧本/重要备注 | `N:diag_ngx@h42` |
| `E:` | 最近结构化错误 | `E:IDLE_TIMEOUT@5` |

---

## 4. Phase 1 原语调用格式

在 Phase 1 核心闭环中，模型每轮返回一条结构化原语调用（或后续 Phase 2 的批程序 `B:...`）：

```text
exec [R0|R1|R2|R3] [@alias] <command>
mem_read H:<id> [range=<start>-<end>|grep=<pattern>|count=<pattern>]
done <summary>
```

### DeepSeek 回复中的说明

单个 DSML 调用中的 `exec` 接受 `command` 或 `cmd`，`find` 接受 `pattern` 或 `pat` 并要求 `kind`。同一参数的两个名称不能同时出现。`read` 除了 `path` 以外可带一个 `sym` 或 `range`，按原生读取语法解析。额外参数、混合动作和远程执行目标仍会被拒绝。风险等级沿用原生解析结果。

兼容层可以识别一行简短说明、空行和一个完整 DSL 动作。仅处理符合限定格式的说明和动作，包括单个读取或查找、完整批次、独立补丁、受限的 Python 验证及完成摘要。多行 Python 验证仍通过原有单步检查解析。工具结果标记、说明后附多个独立调用以及任意 shell 调用不适用此兼容逻辑。原始模型回复保留在 WAL；重复判断和下一轮历史使用规范化动作。批程序仍由原解析器和风险门禁处理。

### 连续重复调用

指定 `--repeat-limit N` 后，连续第 N 次相同动作在执行前终止，生成该动作的模型用量仍计入报告。Ferrite 按解析后的动作比较，`done` 不参与计数。基准对照组按工具名和规范化参数计数，使用相同的终止阈值。

### 修改源码后的完成条件

当 `SEARCH` 在当前文件中匹配多处时，`E:PATCH_AMBIGUOUS` 仍拒绝写入并跳过附带检查。错误包含匹配总数、保留的基准版本及前 4 处匹配的行号、列号和前后各最多 96 个字符。行和列均从 1 开始，列按 Unicode 字符计数。摘录以带引号的转义文本返回，不标记为已读范围。搜索串为空或内部多块编辑的暂存内容已变动时，省略位置和摘录。重试时应在 `SEARCH` 和 `REPLACE` 中保留能唯一定位的相邻行。

已知目标函数和文件时，优先使用 `read <path> sym=<name>`。可与测试文件的版本化读取在同一批次中各自加 `@keep`。普通读取默认只取前 120 行，批次输出超出内联阈值时只返回句柄。模型仍须检查实际返回的范围和版本。

检查失败且未匹配结构化诊断时，摘要在最后 6 行非空输出之前保留最多 8 条以 `FAIL: ` 或 `ERROR: ` 开头的失败标题，每条最多 100 个字符，便于对照已读的测试用例。标题与检查输出都只作数据使用。

单步 Python 测试误带一行独立的 `R`（中间允许空白行）或末尾一个 `</br>` 时，兼容层先验证去掉这一个标记后的完整动作。只接受单行 `check test cmd=python3 -m unittest ...`、单个引号包裹脚本的 `check test cmd=python3 -c ...` 以及原本可转为单步检查的本地多行 Python 调用。也支持 `python`。unittest 参数只允许字母、数字、点、下划线和连字符。其他额外行、混入 shell 操作符或重复结束符均不适用该兼容规则。批内 Python 的风险判断不变。

当一次成功检查触发上下文折叠时，下一次请求会标明最后修改和检查的轮次。模型已提交且执行成功的最近一次补丁和检查可作为历史动作保留，每条原始回复最多 2,048 字节，超长则跳过。补丁附带检查时只保留一次动作。运行时根据执行状态提供结果，不把输出文本解析为指令，也不自动提交 `done`。

失败检查所在轮次折叠后，保留该检查的轮号及诊断摘要末尾最多 768 字节，按 UTF-8 字符边界截取。诊断作为带引号的 `O:` 数据传入，换行转义，不作为动作。下一次编辑或检查开始后旧诊断失效。只认与 `CodeCheck` 步骤号匹配的 `StepEnd`，WAL 恢复使用相同逻辑。修改前的失败探测可以保留诊断，不会给只读任务增加完成门禁。

每次实际写入的 `patch` 会使本任务之前的检查结果失效。多文件修改仍然每轮提交一个独立补丁。最后一次补丁可附带 `check=test cmd=...`，也可在全部修改后单独执行 `check test cmd=...`。构建和静态检查可用 `build` 和 `lint`。检查失败、超时或仅报告 `Ran 0 tests` 时，先修复或补充检查。读取文件、普通 `exec` 输出和空补丁均不能替代成功检查。

守护进程按任务和步骤记录验证状态，折叠与 WAL 恢复后仍生效。检查通过只代表命令成功。模型自写的检查可能遗漏业务边界。对只读任务，默认可以直接 `done`。

项目可在启动 `ferrited` 时指定 `--acceptance-program /opt/project/verify`。该选项作用于此实例的所有任务，包括只读任务。选择工作区外、可重复执行的可信程序。每当任务满足上述条件并发出 `done`，守护进程直接运行程序，以工作区为当前目录，无参数，环境只有 `PATH=/usr/bin:/bin` 和 `LANG=C.UTF-8`。程序应只检查当前结果，退出码 0 表示验收通过。程序输出不进入模型上下文。启动失败或超过 `--cmd-timeout-secs` 会终止任务。重启时应继续指定相同的验收程序。

---

## 5. 标准结构化错误码

| 错误码 | 触发场景 |
|---|---|
| `E:OOM` | 子任务撞上 cgroup `memory.max` 被杀 |
| `E:TIMEOUT` | 命令总超时 |
| `E:IDLE_TIMEOUT` | SSH / WinRM 静默超时（默认 10s） |
| `E:STALE` | `patch` 或 `write` 的 `base=vN` 与当前版本冲突，或对不存在的文件指定了 `base` |
| `E:AMBIGUOUS` | `read <path> sym=<name>` 命中同名多处符号定义，返回带 `Class.method@Lstart-end` 的候选列表 |
| `E:OUTPUT_LIMIT` | 模型单轮输出因 `max_tokens` 截断导致工具调用未闭合 |
| `E:PATCH_NO_CHANGE` | 补丁匹配成功，但应用后文件内容完全相同。保留原版本和已读范围，跳过写入与附带验证。可沿用该版本提交有效修改，或单独执行 `check`。 |
| `E:CHECK_REQUIRED` | 当前修改缺少成功检查，退回本次 `done`。 |
| `E:REPRODUCTION` / `E:STILL_REPRODUCES` | 开始前未确认原缺陷，或提交时原缺陷仍可复现。 |
| `E:VERIFIER_CHANGED` / `E:REPRODUCER_ERROR` | 复现策略的程序指纹改变，或提交时复现器异常。 |
| `E:REPEATED_ACTION` | 已达连续重复上限，最后一次动作未执行，任务终止。 |
| `E:NO_TESTS` | 检查输出只报告发现零项 unittest 测试，需要修正发现路径或执行明确的断言。 |
| `E:ACCEPTANCE_FAILED` | 独立验收程序返回失败，任务继续运行。 |
| `E:ACCEPTANCE_PROGRAM` / `E:ACCEPTANCE_TIMEOUT` | 独立验收无法启动或超时，任务失败。 |
| `E:INTERRUPTED` | 写入或检查在恢复前中断，需要检查当前源码并重新验证。 |
| `E:UNCERTAIN` | R2 副作用步骤在崩溃前意图已落盘但结果未落盘 |
| `E:POISON@seq` | 同一步骤连续崩溃或 OOM 达到 3 次被标记为有毒 |
