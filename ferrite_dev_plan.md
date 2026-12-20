# Ferrite 开发计划 v4

> 代号 **Ferrite**（铁氧体，即早期计算机的磁芯内存）
> 守护进程 `ferrited` · 客户端 `ferctl` · 任务配置 `ferrite.toml` · 设备登记 `devices.toml` · 极简 init `ferrite-init`

---

## 一、定位

Ferrite 是面向真实计算环境的 Agent 运行时。优先解决运维排障、跨步骤长任务和故障恢复，同时支持阅读、修改和验证项目代码。项目的首要验收标准是任务通过率和每成功解决一项任务的成本。

1. **解决资源膨胀**：Windows/Mac 上的 Agent 长时间运行后，内存和硬盘占用不断增长。Ferrite 跑在有硬上限、用完可丢弃的 Linux 环境里（本机微型虚拟机，或远程 VPS/NAS），宿主机不再累积占用。
2. **控制完成任务的总成本**。运行时托管上下文、工具结果和验证状态，减少无效往返和重复读取，同时计入输出、失败和重试的开销。
3. **撞上硬上限或重启后能继续运行**：任何崩溃、超限、重启之后，任务都从断点继续，**有副作用的步骤不重复执行**。

Windows 原生任务（GUI、PowerShell、Windows 工具链）通过**远程连接对应的设备**完成，连接方式由设备登记表统一管理。

### 验收成本模型

主指标按运维、编程分别统计，并同时报告合计。令 U 为未缓存输入、H 为缓存输入、O 为输出，对应单价按每百万 Token 计。按同一预登记价格表比较各组，价格变化后另起报告。模型费用估算与供应商账单、环境费用分开。

$$
C_{solve} = \frac{\sum_{全部尝试}(U p_u + H p_h + O p_o)}{10^6 \times 成功次数}
$$

零成功时不定义单位成功成本，仍报告总开销。基础设施出错、缺失用量和缺失评分须标为未完成，不能按零开销补齐。全部样本用于主结论，共同成功子集仅用于诊断。相同任务的多次尝试不是独立新题。

### 输入 Token 诊断模型

$$
\text{总输入成本} \approx \sum_{\text{每轮}} \left( P \cdot r_{\text{cache}} + S_{\text{state}} + E_{\text{recent}} \right)
$$

其中 P 是前缀长度，r_cache 是缓存价格系数（约 0.1），S_state 是状态寄存器，E_recent 是最近的事件。

| 优化手段 | 作用于 |
|---|---|
| **推测式多步批执行**（核心） | 轮数 ↓↓ |
| **代码原语 + 文件版本去重** | 编程任务的 E ↓↓ |
| 前缀锁定，吃满缓存 | P 的单价 ↓ |
| 状态寄存器 + 检查点折叠 | S + E 不随任务时长增长 |
| 输出清洗 + 句柄分页 + 编译器输出解析 | E ↓ |

---

## 二、量化目标

首先比较增强对照 B 与 Ferrite 原生 C 的通过率和单位成功成本，再比较 C 与同一运行时的 DSL 组 D。下面的历史 Token 和轮数目标仅保留作诊断，不能单独用于宣布通过。相对成熟第三方工具节省 30%～40% 属于待验证假设，未完成同条件测量前不作承诺。

| 维度 | 指标 | 目标 |
|---|---|---|
| 输入 Token（运维） | 运维基准集，总输入 Token（按缓存折算后） | 比对照组降低 60%~80% |
| 输入 Token（编程） | 编程基准集，总输入 Token（按缓存折算后） | 比对照组降低 40%~60% |
| 往返轮数 | 两组基准集的模型调用次数 | 运维降低 50% 以上，编程降低 30% 以上 |
| 成功率 | 两组基准集的完成率 | **不低于**对照组 |
| 内存 | `ferrited` 常驻内存（匿名页） | < 30MB；自身 cgroup 上限 64MB |
| 长时间运行 | 连续 24 小时后宿主机内存、磁盘增量 | 约为 0（包括虚拟机进程占用和虚拟磁盘文件大小） |
| SSH / WinRM | 连接超时 / 静默超时 | 5s / 10s 熔断，返回结构化错误码 |
| 断点续跑 | 子任务 OOM、kill -9、断网、虚拟机或宿主机重启 | 任务全部能继续；R2 及以上步骤零重复执行；恢复时间 < 3s（不含开机） |

> 降幅数字是待验证的假设，以 Phase 0 的对照组数据为准，逐阶段修正。

---

## 三、核心机制：推测式多步批执行

### 1. 思路

对**只读、低风险、结果容易预判**的步骤（ls、cat、grep、outline、systemctl status、Get-Service），让模型**一次预测接下来的多步**，并为每一步附上条件守卫。agentd 在本地按顺序执行，**只在命中返回条件、遇到意外错误或整批跑完时**才回到模型。

```
传统做法：ls → 模型 → cat → 模型 → grep → 模型 → status → 模型   (4 轮)
Ferrite： [ls ▸ cat ▸ grep ▸ status + 守卫] → 模型                  (1 轮)
```

### 2. 批程序 DSL（草案）

```
B:max=8,t=30s
1 ls /var/log/nginx                       ?empty>R:no_logs
2 tail -n500 /var/log/nginx/error.log     ?rc!=0>R
3 grep -c upstream_timeout @2             ?eq(0)>R:no_timeout  ?gt(0)>4
4 grep -oE 'upstream: "[^"]+"' @2 |sort|uniq -c  @keep
5 @215 Get-Service backend | % Status      ?ne(Running)>R:backend_down @keep
6 @h42 ss -ltn sport=:8080                 ?empty>R:port_closed @keep
R
```

| 语法 | 含义 |
|---|---|
| `B:max=,t=` | 批程序头：最大步数、总超时 |
| `@N` | 引用第 N 步的输出（存在句柄池，不进入上下文） |
| `@别名` 放在行首 | 在登记的设备上执行（见第六节） |
| `?cond>action` | 守卫。条件：`rc!=0` `empty` `nonempty` `match(re)` `nomatch(re)` `eq/gt/lt(n)` `ne(s)` `timeout`；动作：`>N` 跳到第 N 步，`>R[:tag]` 带标签返回，`>X` 中止 |
| `@keep` | 这一步的输出（清洗后）带回给模型；没有标记的步骤只返回状态 |
| 默认行为 | 没有命中守卫就顺序执行下一步；出现**未预期的错误**时自动返回 |

### 3. 返回给模型的内容

```
BR:R:backend_down@5|ok:1-4|keep:4=H:m3(12L),5="Stopped"
```

### 4. 安全分级（决定哪些命令能进批程序）

| 级别 | 示例 | 在批程序中 |
|---|---|---|
| R0 只读 | ls、cat、grep、outline、read、ps、Get-*、curl GET（白名单内） | 自由批量执行 |
| R1 可回滚的写 | 沙箱 tmpfs 内的写；对 **git 干净工作区**的 patch | 允许 |
| R2 有副作用 | 重启服务、改配置、外发请求、对非 git 文件的写、Stop-Service | **强制断批**，返回给模型确认 |
| R3 高危 | rm -rf、DROP、Remove-Item -Recurse、生产变更、注册表写入 | 断批，并走 IM 人工审批 |

分级规则来自 `ferrite.toml` 的命令规则（前缀或正则）加内置规则库（含 PowerShell 动词表）。**无法分类的命令一律按 R2 处理。**

### 5. 提高预测命中率

- 前缀里放 3~5 个批程序示例（运维、编程、Windows 各一类），这部分可以缓存。
- 记录每一批的预测命中率，写入 WAL；命中率低的任务类型自动降低 `max`。
- 剧本固化：同一套批程序多次成功后，保存为具名剧本（`N:run diag_ngx h42`）。

---

## 四、代码原语

### 1. 原语列表

| 原语 | 作用 | 返回 |
|---|---|---|
| `outline(path\|dir, depth=)` | 用 tree-sitter 生成符号大纲：类、函数、行范围；目录级时生成压缩的仓库地图 | `F:src/auth.rs#v1` + 符号树 |
| `read(path, sym=\|range=)` | 按符号或行范围读取，不读整个文件 | 片段内容 + 版本号 |
| `find(pattern\|sym, kind=def\|ref)` | 用 ripgrep 加 tree-sitter 查找定义或引用 | 紧凑的位置列表 `path:line:sym` |
| `patch(path, base=vN, edits)` | 用 search/replace 块编辑，`base` 是版本前置条件 | `ok v(N+1) +3-1` 加检查结果摘要 |
| `check(kind=build\|test\|lint)` | 运行构建、测试或 lint，并解析输出 | 结构化错误列表 |

### 2. 文件版本去重（编程任务省 Token 的关键）

agentd 为每个会话维护一张**已读文件版本表**：`路径 → (内容哈希, 版本号, 已发送给模型的片段范围)`。

| 情况 | 返回给模型 |
|---|---|
| 再次读取，文件没变，片段已经发过 | `=same F:auth.rs#v3 L40-88`（零内容） |
| 文件变了（被 Agent 自己或外部修改） | 只返回相对上次已读版本的 **unified diff** |
| patch 成功 | 只返回 `ok v4 +3-1`，不回显整个文件 |
| patch 的 `base` 过期 | `E:STALE base=v3 cur=v5` 加两个版本之间的差异 |

检查点折叠时，文件内容**不进入快照**，只保留版本表摘要（`seen: auth.rs#v4 L40-88, ...`）。需要时由模型重新 `read`；文件没变化时，版本表会让这次读取变成按需片段。

### 3. 编译器和测试输出解析

内置常见工具链的解析器：rustc/cargo、tsc/eslint、gcc/clang、go、pytest、jest、dotnet/msbuild。把输出转成：

```
E:src/auth.rs:42:E0308:mismatched types,expected &str found String
E:src/auth.rs:57:E0425:cannot find value `tok`
+3 similar(E0308) H:c7
```

重复错误自动合并，完整输出存进句柄。

### 4. 代码工作区放在哪

- **默认：工作副本放在虚拟机数据盘上**（git clone 或同步），读写速度快，可以配合 OverlayFS 实现可回滚。完成后通过 git（commit/patch）交付回宿主机。
- 可选：通过 virtiofs 直接挂载宿主机目录。Windows 上这种方式的 I/O 很慢，只适合小项目。
- 宿主机上的文件被外部修改时（例如你在 IDE 里改了代码），通过同步检测更新版本表，模型下次读取时只拿到差异。

---

## 五、上下文管理

### 布局

```
┌─────────────────────────────────────────────┐
│ ① 不可变前缀（打缓存断点）                  │ 系统指令 + 原语 + DSL 字典 + 批程序示例
├─────────────────────────────────────────────┤
│ ② 检查点快照                                │ 状态寄存器 S/F/H/N/E + 已读文件版本表摘要 + 设备别名表
├─────────────────────────────────────────────┤
│ ③ 追加事件流（只追加）                      │ 批程序 / 批返回 / read / patch / mem_read
└─────────────────────────────────────────────┘
        ↓ 原始输出与完整历史
  句柄池（映射到持久盘文件，LRU，默认 64MB） + 二进制 WAL
```

### 规则

- **只追加**：事件流不改写，从前缀到当前位置一直命中缓存。
- **检查点折叠**：③ 超过阈值（例如 6K Token 或 N 轮）时，由**确定性代码**合并成新的 ②，只牺牲这一次缓存命中。
- **原语总表**：`exec`、`batch`、`mem_read`、`outline`、`read`、`find`、`patch`、`check`、`browse`（P6）、`gui`（P6）、`done`。
- **渲染边界**：只有 `done` 和审批请求会翻译成自然语言，翻译交给模板或小模型。

### 模型接入

OpenAI 兼容和 DeepSeek 默认使用原生函数调用。模型每轮提交一个结构化动作，批次为单个工具的步骤列表。DSL 保留为内部批执行协议、兼容接口和实验组。二者共用执行、重复计数、风险判断和验收门禁。Mock 和当前 Anthropic 后端仍走 DSL。

| 后端 | 缓存方式 |
|---|---|
| Anthropic | 显式 `cache_control` 断点，打在 ① 末尾和 ② 末尾 |
| OpenAI 兼容 | 自动前缀缓存（需超过 1024 Token），前缀逐字节稳定 |
| 本地 vLLM / llama.cpp | 开启 prefix caching |

---

## 六、设备登记与远程连接

### 1. 连接方式优先级

| 目标 | 方式（按优先级） | 说明 |
|---|---|---|
| Linux / Mac | SSH | 复用 SSH 连接池 |
| Windows 命令行 | ① **OpenSSH + PowerShell**（Win10 1809 以后自带） ② WinRM（5985/5986） | 优先 SSH，和 Linux 共用连接池和熔断逻辑 |
| Windows GUI | ③ **RDP + UIA 语义树** ④ RDP 截图兜底 | 见第 4 小节 |

### 2. 首次连接流程

模型第一次引用一个未登记的地址时（例如 `exec 192.168.1.215 ...`），agentd 挂起这一步：

1. **探测**：检查 22 / 5985 / 5986 / 3389 端口，识别操作系统和 shell 类型（pwsh 版本、bash 等）。
2. **通过 `ferctl` 或 IM 询问用户**：

```
发现新设备 192.168.1.215 (Windows 11 23H2, OpenSSH + pwsh 7.4, RDP 可用)
连接方式： [SSH+pwsh (推荐)]  [WinRM]  [RDP]
记录到：   [全局]  [本项目]  [仅本次]
别名：     [215]    ← 默认取 IP 末段，可修改
凭据：     [使用已有密钥]  [输入密码]  [导入密钥]
```

3. 选择"全局"或"本项目"后写入对应的 `devices.toml`，之后模型只用 `@215` 引用这台设备。
4. 选择"仅本次"则只在当前任务有效，任务结束后清除。

### 3. 设备登记表

两级存放，项目级优先于全局：

- 全局：`<数据盘>/ferrite/devices.toml`
- 项目：`<项目>/.ferrite/devices.toml`（**不含凭据**，可以提交到仓库，方便团队共享）

```toml
[device.215]
addr     = "192.168.1.215"
os       = "windows"
method   = ["ssh", "winrm", "rdp"]   # 按顺序尝试，前一种失败自动切换到下一种
user     = "admin"
shell    = "pwsh"
cred     = "vault:215"               # 指向加密凭据库，模型看不到
jump     = "h42"                     # 可选，跳板机
rdp      = { width = 1280, height = 800, uia = true }
probed   = { os_ver = "11 23H2", pwsh = "7.4", at = "2026-12-10T11:02" }
risk     = "R2"                      # 这台设备上所有写操作的最低风险级别（例如生产机设为 R3）
```

**别名规则：**
- 默认取 IP 末段（`215`）。冲突时依次建议 `1.215`（末两段）或 `w215`（操作系统前缀加末段）。
- 用户可以随时修改：`ferctl dev alias 215 build-win`。
- 一台设备可以有多个别名。

**凭据**：存放在加密凭据库里（age 加密文件，主密钥由 `ferctl` 在宿主机的系统钥匙串中保管）。凭据只有 agentd 可以读取，**永远不进入模型上下文**。

### 4. Windows 适配细节

- **PowerShell 调用**：`pwsh -NoProfile -NonInteractive`，注入 `$ProgressPreference='SilentlyContinue'`，强制 UTF-8 输出，长命令同样脱离会话运行（`Start-Process` 或计划任务，加 `.rc` 标记文件）。
- **输出清洗**：PowerShell 默认的表格和对象格式很冗长，自动追加精简格式（只选关键属性，用 CSV 或单行格式输出）。
- **GUI（P6 阶段）**：
  - 用 FreeRDP 在虚拟机里建立 RDP 会话，得到一个真实的交互式桌面。
  - 通过 RDP 会话启动一个很小的 Rust 辅助程序 `fe-uia.exe`（按需上传到 %TEMP%，用完删除）。它读取 Windows UI Automation 树，剪枝后输出短 ID 文本，和浏览器的无障碍树一样：`[7] Button "确定"`。
  - 无法识别的控件（自绘界面、游戏、Canvas）才截取局部截图兜底。
  - 注意：SSH 和 WinRM 会话运行在非交互的 Session 0，看不到桌面，所以 GUI 操作必须走 RDP 会话。

---

## 七、I/O 引擎

- **输出清洗**：剥离 ANSI 转义码，处理 `\r` 进度条，折叠连续重复行，去掉时间戳噪声（可配置）。
- **句柄分页**：清洗后超过 1.5KB 的输出存入句柄池，只返回头 15 行、尾 15 行和 `H:id`。`mem_read(H, grep=|range=|count=)` 按需检索。
- **SSH**：`russh` 按 host+user 维护连接池；不分配 PTY；注入 `PAGER=cat`、`DEBIAN_FRONTEND=noninteractive`、`GIT_TERMINAL_PROMPT=0`；连接超时 5s，静默超时 10s，超时返回 `E:IDLE_TIMEOUT` 加末尾 10 行。
- **WinRM**：同样的双层超时和错误码。
- **浏览器（P6）**：`chromiumoxide` 拉取 CDP 无障碍树，剪枝后生成短 ID；局部截图兜底；内存看门狗超过 800MB 或空闲超时就重启浏览器。

---

## 八、资源与沙箱

- **cgroup v2**：每个任务一个 cgroup（`memory.max`、`pids.max`、`cpu.max`），任务结束用 `cgroup.kill` 整组回收。
- **ferrited 自身**放在独立 cgroup 里（`memory.max=64M`），超限后由 init 重启，再走恢复流程。
- **任务工作层**：OverlayFS upperdir，介质按 `persist` 策略选择（见第九节）。**任务结束后**宿主机零残留。
- **持久数据**：WAL（定额轮转，例如 512MB）、运行中任务的状态和工作层、代码工作副本、设备登记表和凭据库、导出的产物。
- **隔离**：clone3 创建 namespace，加 Landlock 路径限制和 seccomp 系统调用过滤。
- **出网**：沙箱默认断网，loopback 上的转发器桥接到 agentd 的代理，按白名单放行并记入审计。
- **预热池**：2~4 个通用槽位，注入任务时再挂载 overlay、应用 Landlock，目标延迟 < 30ms。

---

## 九、崩溃恢复与断点续跑

### 1. 故障分级

| 级别 | 场景 | 处理 |
|---|---|---|
| L1 | 子任务撞上 cgroup 上限被杀，或超时 | ferrited 不受影响；返回 `E:OOM` 或 `E:TIMEOUT`，模型换方案，或在配额内申请更大限额重试 |
| L2 | ferrited 崩溃，或自身超限被杀 | ferrite-init 在 1s 内重启它，重放 WAL 恢复所有任务 |
| L3 | 虚拟机、宿主机或整机重启 | 开机后自动从持久盘上的 WAL 恢复 |

### 2. WAL 语义：先记意图，再执行

```
STEP_BEGIN(task, seq, target, cmd, risk, idem_key)  → 落盘
          ……执行……
STEP_END(task, seq, rc, handle, digest)             → 落盘
```

- **fsync**：R0、R1 步骤按批合并提交；**R2 及以上执行前必须 fsync**。
- 模型的每次请求和响应、审批卡片状态、文件版本表的变化都写入 WAL。

### 3. 执行到一半的步骤

| 风险 | 处理 |
|---|---|
| R0 / R1 | 直接重跑（patch 会先检查版本前置条件，天然幂等） |
| R2 | **不重跑**。先执行配套的状态探测，把结果作为 `E:UNCERTAIN` 交给模型决定 |
| R3 | 不重跑，挂起任务并推送 IM，由人确认 |

### 4. 远程长命令脱离会话运行

```
Linux:   setsid nohup sh -c '<cmd>; echo $? > /tmp/fe/<id>.rc' > /tmp/fe/<id>.log 2>&1 &
         （远端有 systemd 时优先用 systemd-run --unit=fe-<id>）
Windows: Start-Process / 计划任务 → %TEMP%\fe\<id>.log 与 .rc
```

恢复后重新连接，根据 `.rc` 文件判断命令已完成还是仍在运行，接着读取日志。

### 5. 工作层持久策略（`persist`）

| 策略 | upperdir 介质 | 重启后 | 适用场景 |
|---|---|---|---|
| `none` | tmpfs | 工作层丢失，从最近一步重新生成文件 | 纯诊断、只读排查 |
| `checkpoint` | tmpfs，每次检查点时快照到磁盘（zstd 压缩） | 恢复到最近的检查点 | 中等规模的产出 |
| `disk` | 持久盘上的限容目录（XFS project quota 或 loop 镜像） | 完整恢复 | 编程、编译、长时间任务（**编程任务的默认值**） |

### 6. 其他状态的恢复

- **句柄池**：映射到持久盘文件，重启后句柄依然有效。
- **上下文**：用 WAL 中最近的检查点加之后的事件逐字节重建，前缀缓存在有效期内仍能命中。
- **SSH / WinRM / RDP**：连接按需重新建立；RDP 会话断开后重连，UIA 树重新拉取。
- **浏览器**：cookie 和存储定期持久化，恢复到最近一次访问的 URL。

### 7. 防止崩溃循环

同一步骤导致崩溃或 OOM 超过 3 次，标记为"有毒"，不再执行。任务挂起，返回 `E:POISON@seq`，并推送 IM 通知。

---

## 十、部署形态与宿主机回收

| 形态 | 适用场景 |
|---|---|
| A. Linux 上作为普通服务 | VPS、NAS、迷你主机；开发调试阶段的首选 |
| B. **本机微型虚拟机**（主推） | Windows（WSL2 / Hyper-V）、Mac（Virtualization.framework） |
| C. 只读固件镜像 | QEMU、Firecracker、实体机；A/B 分区升级 |

### 形态 B 的磁盘布局

- **系统盘**：只读，30~50MB（不含浏览器）。
- **数据盘**：持久，存放 WAL、运行中任务、代码工作副本、设备登记表、凭据库。

### 宿主机侧回收（防止虚拟机本身变成新的膨胀源）

| 问题 | Windows | Mac |
|---|---|---|
| 虚拟机内存不还给宿主机 | WSL2 开启 `autoMemoryReclaim=dropcache`；Hyper-V 使用动态内存 | virtio-balloon，空闲时缩小 |
| 虚拟磁盘只增不减 | 稀疏 vhdx 加定期 `fstrim`；`ferctl vm compact` 收缩 | 稀疏 raw 镜像加 `fstrim`，APFS 自动回收空洞 |
| 数据盘容量 | 固定上限（例如 20GB），WAL 和工作层都有配额 | 同左 |

`ferctl` 每天或在任务结束后自动执行一次 trim 和压缩，并把宿主机侧的占用情况写入监控指标。

---

## 十一、工程结构（Rust workspace）

```
ferrite/
├─ crates/
│  ├─ fe-proto      协议类型、postcard 编码、版本号
│  ├─ fe-dsl        状态行 DSL 与批程序 DSL 的解析、校验、序列化
│  ├─ fe-wal        二进制 WAL（BEGIN/END 两段记录）、恢复、回放、成本审计
│  ├─ fe-task       任务状态机、恢复调度、毒步骤检测
│  ├─ fe-ctx        上下文布局、检查点折叠、缓存断点
│  ├─ fe-llm        模型后端适配（Anthropic / OpenAI 兼容 / 本地）
│  ├─ fe-exec       批执行器、守卫引擎、安全分级（含 PowerShell 规则）
│  ├─ fe-io         输出清洗、句柄池
│  ├─ fe-code       tree-sitter 大纲、按符号读取、文件版本表、patch、编译器输出解析
│  ├─ fe-ssh        russh 连接池状态机
│  ├─ fe-win        PowerShell 适配、WinRM 客户端、RDP（FreeRDP）+ UIA 桥接
│  ├─ fe-devices    设备登记表、首次连接探测、别名、加密凭据库
│  ├─ fe-sandbox    cgroup、namespace、overlay、Landlock、seccomp
│  ├─ fe-browser    CDP 无障碍树（P6）
│  └─ fe-gateway    IM 审批（Telegram / 飞书 / 企微，长连接或轮询）
├─ bins/
│  ├─ ferrited      守护进程（musl 静态编译，tokio current_thread）
│  ├─ ferctl        跨平台客户端（含虚拟机管理、宿主机回收、设备管理、钥匙串）
│  ├─ ferrite-init  极简 PID 1
│  └─ fe-uia        Windows UIA 辅助程序（P6）
├─ bench/           运维与编程两组基准任务，以及对照 Agent
└─ image/           Alpine/Buildroot 镜像脚本
```

---

## 十二、分阶段路线图

> **实测进度与验收台账**：各阶段真实模型基准（`deepseek-flash`）、单元测试、远端回放与剩余缺口的最新汇总见 [docs/verification-ledger.md](docs/verification-ledger.md)。

### 当前优先级（覆盖原阶段工期）

1. **P0 泛化验证**。首批 SWE-bench Lite、Terminal-Bench 2 各 10 题，按 6/2/2 划分开发、验证、冻结测试集。只在开发集调优。固定模型、构建、题目、执行环境、验收器、单价、协议和预算。每题每组至少 3 次，轮换执行顺序，公布中位数、范围和全部尝试的费用。验证与测试只看汇总。历史 16 道题和原两道留出题降为内部回归。
2. **P0 对照和完成验收**。A 保留整文件读取，B 增加按行读取、仓库索引、搜索、精确替换和压缩，C 使用 Ferrite 原生工具，D 使用 Ferrite DSL。E 为独立第三方 Agent，先记录版本、模型和适配差异，再单独报告。Bug 修复可启用可信复现程序和回归程序。查询任务不强加失败前提。公开任务由外部评分器裁决，模型提交 done 不等于评分通过。
3. **P1 生态与长任务**。先支持 MCP、Skills、AGENTS.md，以及长任务记忆、断点恢复验证，再评估分级模型调度。
4. **后续交付**。运维连接、隔离和审批优先于 GUI。原 Phase 4–6 的扩展开发继续暂停。以下阶段保留为工程范围索引，周数仅代表旧估算。

评测操作和边界见 [P0 评测说明](docs/p0-evaluation.md)。

### Phase 1：核心闭环与恢复底座（第 2~4 周）
- `fe-proto`、`fe-wal`（从第一天起按 BEGIN/END 加恢复语义设计）、`fe-task`、`fe-dsl`（状态行）。
- `fe-io` 输出清洗与句柄池；`fe-ctx` 三段式布局、缓存断点、检查点折叠。
- `fe-llm` 接 Anthropic 与 OpenAI 兼容后端；`exec`、`mem_read`、`done` 原语；`ferctl` 下发任务、查看时间线。
- **验收**：运维基准能跑通；10MB 日志单次返回小于 500 Token；长任务的上下文体积有上限；内部循环中没有自然语言；任意时刻 kill -9 后任务都能继续，且不重新调用已完成的模型请求。

### Phase 2：推测式批执行（第 5~6 周）★
- 批程序语法、守卫引擎、`@N` 引用、`@keep`；安全分级 R0~R3，R2 及以上强制断批。
- 批程序示例写入前缀；记录预测命中率并自适应调整；剧本固化。
- **验收**：运维基准上轮数降低 50% 以上、输入 Token 降低 60% 以上，成功率不低于对照组；没有任何 R2 及以上命令在批程序中被执行。

### Phase 3：代码原语（第 7~8 周）★
- `fe-code`：`outline`、`read`、`find`、`patch`、`check`；文件版本表与差异返回；编译器和测试输出解析（先做 rustc、tsc、pytest、go）。
- 代码工作区放在数据盘上，`persist=disk`，通过 git 交付。
- **验收**：编程基准上输入 Token 降低 40% 以上、轮数降低 30% 以上，成功率不低于对照组；同一未变文件在会话内重复读取时零内容返回。

### Phase 4：远程设备与资源回收（第 9~10 周）—— MVP 线
- `fe-ssh` 连接池、双层超时；`fe-win` 的 PowerShell 和 WinRM；`fe-devices` 的首次连接探测、询问、全局或项目级登记、别名、加密凭据库；批程序支持 `@别名`。
- `fe-sandbox` 第一步：cgroup v2、工作层的三种 `persist` 策略、整组回收、ferrited 自身的上限。
- 远程长命令脱离会话运行（Linux 与 Windows）；状态未知步骤的探测；毒步骤检测。
- **验收**：
  - 故意制造 SSH 或 WinRM 阻塞，10 秒内熔断。
  - 首次连接新设备时会询问记录方式和别名；之后用 `@别名` 直接连接；凭据从不出现在 WAL 的模型上下文里。
  - 通过 SSH+pwsh 完成一个 Windows 服务排障基准任务。
  - 混沌测试：随机 OOM、kill -9、断网、重启各 50 次，任务全部能继续，R2 及以上步骤零重复执行。

### Phase 5：本机微型虚拟机与宿主机回收（第 11~12 周）
- `ferrite-init` 加 Alpine 镜像；系统盘与数据盘分离。
- `ferctl vm up`：Windows 用 WSL2/Hyper-V，Mac 用 Virtualization.framework；内存回收配置；`ferctl vm compact` 定期 trim 和压缩。
- **验收**：在 Windows 和 Mac 上各跑完两组基准；**连续 24 小时后，宿主机上虚拟机进程内存和虚拟磁盘文件大小的增量约为 0**；任务运行中强制关闭虚拟机或重启宿主机，开机后任务自动继续。

### Phase 6：完整隔离、审批与 GUI（第 13~15 周）
- namespace、Landlock、seccomp；出网代理加白名单；预热池。
- `fe-gateway`：先做 Telegram，再做飞书；R3 命令和首次连接设备的询问都可以通过 IM 完成。
- **Windows GUI**：FreeRDP 会话 + `fe-uia.exe` 语义树 + 局部截图兜底。
- **浏览器**：`fe-browser` 无障碍树、短 ID、内存看门狗。
- **验收**：死循环、爆内存、越权读写都被拦截；聊天软件能派发任务、完成审批和设备登记；用 UIA 语义树完成 2 个 Windows GUI 操作（单步交互小于 500 Token）；用浏览器语义树完成 3 个网页表单操作。

### Phase 7（之后，可选）：固件化
- 只读镜像加 A/B 分区升级；含浏览器的镜像约 200~250MB（squashfs 压缩）。

### 后续兼容性目标（待排期）

| 能力 | 接入范围 | 验收重点 |
|---|---|---|
| `AGENTS.md` | 从仓库根目录到目标文件所在目录解析适用指令，按路径确定作用域和优先级 | 嵌套目录、跨目录任务、文件变更和恢复后均能追溯生效指令 |
| Skills | 发现 `SKILL.md`，按任务加载命中的技能与其相对路径资源 | 未使用的技能不占用正文上下文，脚本执行沿用现有风险分级 |
| MCP | 按需发现工具、读取参数模式并调用，将结果接入句柄池与时间线 | 工具输出按数据处理，保留审批和超时语义，恢复时避免重复提交有副作用的调用 |

---

## 十三、风险与应对

| 风险 | 应对 |
|---|---|
| 批程序预测命中率低 | 记录命中率，自适应调整 `max`；高质量示例；逐步沉淀剧本 |
| 编程任务步骤之间依赖强，批执行收益有限 | 编程任务主要靠代码原语和文件去重省 Token，批执行只用于探查阶段（outline、find、read） |
| 批程序里混入危险命令 | 安全分级加强制断批；无法分类的命令按 R2 处理；设备级最低风险级别 |
| DSL 让模型的判断变差 | 每个阶段都和对照组比较成功率，不达标就回退到半自然语言 |
| patch 和外部修改冲突 | 版本前置条件 `base=vN`，冲突时返回 `E:STALE` 加差异 |
| 远程删库内核拦不住 | 命令分级加 IM 审批 |
| 提示注入（来自网页、命令输出、代码注释） | 凭据只由 agentd 持有；R2 及以上一律断批确认 |
| 凭据泄露 | 加密凭据库，主密钥存放在宿主机钥匙串；项目级登记表不含凭据 |
| Windows GUI 操作不稳定 | 放到最后阶段；优先用 PowerShell 完成，只有确实需要 GUI 时才走 RDP |
| 虚拟机本身占用宿主机资源 | 内存回收、稀疏磁盘、定期压缩，纳入 24 小时验收 |
| 恢复时重复执行有副作用的命令 | 先写意图再执行，R2 及以上执行前 fsync；状态未知只探测不重跑 |
| PID 1 崩溃导致内核 panic | 极简 init 和可重启的 ferrited 分离 |

---

## 十四、下一步

1. 在独立评测机上先做公开开发集的端到端验收，检查镜像、代理、状态重置、官方评分和计量链路。
2. 完成 B/C/D 的开发集三次配对比较，检查失败率、总费用与每成功任务费用。不得用冒烟数据替代公开集报告。
3. 固定候选构建后做验证集与冻结集汇总。需要看详细轨迹的样本永久转为开发用途，并换新留出集。
