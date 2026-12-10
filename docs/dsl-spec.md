# Ferrite DSL 与状态协议规范（定稿 v1）

本文档定义 Ferrite 运行时使用的批程序 DSL、批返回格式、状态行寄存器及原语调用格式。

---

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

---

## 5. 标准结构化错误码

| 错误码 | 触发场景 |
|---|---|
| `E:OOM` | 子任务撞上 cgroup `memory.max` 被杀 |
| `E:TIMEOUT` | 命令总超时 |
| `E:IDLE_TIMEOUT` | SSH / WinRM 静默超时（默认 10s） |
| `E:STALE` | `patch` 的 `base=vN` 与当前版本冲突 |
| `E:UNCERTAIN` | R2 副作用步骤在崩溃前意图已落盘但结果未落盘 |
| `E:POISON@seq` | 同一步骤连续崩溃或 OOM 达到 3 次被标记为有毒 |
