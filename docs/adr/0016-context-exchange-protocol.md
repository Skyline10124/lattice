---
status: accepted
---

# ADR 0016：上下文交换协议 CXP 与 LATTICE 侧的 `act`

## 背景

### 现状

以下按 lattice `main` 的 `70b552a2` 与 lancet `main` 的 `bf35a9e` 核对。

| 方面 | 现状 | 出处 |
| --- | --- | --- |
| 工具执行 | 协调层只经 `ToolExecutor` 与工具侧交互：`open_turn` 在接受事务之前给出本轮目录，槽位提交 `Started` 之后交 `execute` 执行；执行器不写会话库、不重试。生产注入空目录的 `NoTools`，所有会话按纯对话运行 | [ADR 0009 第 2 节](0009-remove-legacy-lancet-tool-executor.md#2-工具执行收窄为-toolexecutor)、`crates/lattice-server/src/turn/tools.rs:103-109` |
| 槽位结局 | 一个槽位对应模型的一次 ToolCall。执行器返回 `Cancelled` 时写为 `Indeterminate(Cancelled)`，理由是分发后的取消不能说明效果没有发生；返回 `Deadline` 时不写终态，槽位读作 `Indeterminate(NoResult)` | [调用槽位](../architecture/session/steps.md#调用槽位)、[ADR 0006 第 7 节](0006-tree-session-and-global-redb-store.md#7-调用槽位) |
| 接回边界 | 父子槽位、receipt 持久化、新工具配置节与对应的会话库升版，在接回前另立 ADR 决定 | [ADR 0009 第 7 节](0009-remove-legacy-lancet-tool-executor.md#7-新-lancet-的接回边界) |
| IM 的工具 | 接回新 LANCET 的 ADR 同时决定 IM 发起的轮次能用哪些工具、是否按发送者区分权限 | [ADR 0011 第 14 节](0011-im-gateway-inside-backend.md#14-工具) |
| lancet-protocol | lancet 仓库的节点协议：Unix 域套接字上 4 字节大端长度前缀的 JSON 帧，单帧至多 8 MiB；`hello`、`describe`、`execute`、`cancel`、`receipt` 五个操作；节点身份 `node_id` 与目录摘要 `catalog_digest`；每个 `invocation_id` 至多执行一次，查询未知 id 时登记围栏；五种结局；每次受理的调用都有回执，断连或超时后经回执对账 | [lancet ADR 0001](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/adr/0001-lancet-protocol.md)、[lancet 协议合同](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/architecture/lancet-protocol.md) |
| lancet 的 `act` | `act` 是 `lancet-node` 对模型可见的唯一工具：节点内的 WASM 组件运行 Starlark 脚本，脚本经句柄方法调用节点的 API 工具。回执中每次子调用只记 `{tool, outcome}`，effect 按整次 `act` 汇总 | [lancet ADR 0002](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/adr/0002-lancet-node-api-tools-and-act.md)、[lancet `act` 合同](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/architecture/lancet-node/act.md)、lancet `crates/lancet-protocol/src/receipt.rs:66-68` |
| 留给 LATTICE 的事项 | 挂载列表、开轮冻结目录、多节点挂载时的工具命名或目标路由，以及是否依据对账结果收敛 `Indeterminate` 槽位 | [lancet 协议合同的范围之外](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/architecture/lancet-protocol.md#范围之外) |

### 问题

1. 生产没有工具。`lancet-node` 已能在 bubblewrap 沙箱中执行，LATTICE 还没有接回它的路径。
2. `act` 在节点内，一个脚本只能编排这一个节点的操作。LATTICE 只拿到整次 `act` 的结局与汇总的 effect，不知道每次子调用做了什么、改了什么；而维护者要的正是逐次的 effect，它是“这一次 agent 对 node 的操作 ctx”。
3. Agent Skills 是技能（写给 agent 的操作规程）的通行格式，需要接入。
4. 槽位的结局规则是在 ReAct 范式下定的：一个槽位是一次不可分的调用。`act` 被取消或超时时，已结算的子调用的 effect 是确定的，按现有规则却只能写成 `Indeterminate(Cancelled)`，或者不写终态。

### 约束

| 约束 | 出处 |
| --- | --- |
| 每个概念只有一个状态持有者与一个规则执行者 | [工程规范](../development/engineering.md#归属) |
| 执行器不向会话库持久化任何记录，也不自行重试 | [ADR 0009 第 2 节](0009-remove-legacy-lancet-tool-executor.md#2-工具执行收窄为-toolexecutor) |
| LATTICE 进程不加载 WASM，不读写工作区中的业务文件 | [ADR 0009 第 1 节](0009-remove-legacy-lancet-tool-executor.md#1-删除旧-lancet-与相关入口)、[领域术语](../reference/glossary.md)的 Local Workspace |
| 配置目录 `~/.lattice` 可信；项目目录随仓库检出、不可信；配置文件中不写 key | [ADR 0010 第 4 节](0010-protocol-adapters-and-configured-providers.md#4-全局配置与凭据) |
| 会话库格式每递增一次，登记一份转换 | [ADR 0015 第 2 节](0015-retain-sessions-across-store-format-upgrades.md#2-每次升版登记一份转换) |
| IPC 的线上形状变化时，递增协议版本 | [ADR 0008 第 11 节](0008-backend-api-commands-view-queries.md#11-协议版本) |
| 一个状态根上只有一个后台，由 systemd user service 托管 | [ADR 0011 第 3 节](0011-im-gateway-inside-backend.md#3-后台由-systemd-user-service-托管) |
| 只支持 Linux，不为其他平台写回退 | [宿主平台](../architecture/platform.md) |

### 维护者已确定的事项

- 2026-12-03：把 lancet-protocol 移入本仓库，演进为接入 Agent Skills 的上下文交换协议（context exchange protocol，下称 CXP）。
- 2026-12-03：CXP 不以 MCP 为主体（“为什么要用 mcp 作为主体”）。只有 LATTICE 消费上下文；effect 是“这一次 agent 对 node 的操作 ctx”，所以 `act` 的子调用要能逐次成为会话事实。
- 2026-12-04：CXP 节点不跟随 agent profile（“nodes 是类似工作区的东西，不是跟着 profile 走的”）。
- 2026-12-04：槽位的结局规则只保留一套（“两份规则了，当初 lattice 定结局规则是在 ReAct 范式下定的”）；会话库不另设“步”，子调用没有自己的 InvocationId。
- 2026-12-04：`lattice-act` 的内存上限做在进程自己的分配器上，不用 rlimit，也不用 cgroup。
- 2026-12-04：暂不合并两个仓库（“暂时不动”）。
- 2026-12-06：CXP 不兼容 MCP，也不做 MCP 的适配，但要做到 MCP 能做到的事（“可以不兼容，甚至可以说不做 mcp 的适配，但是要做到 mcp 能做到的事情”）。能力按 CXP 自己的计划列出，尚未覆盖的几项是后续的发展方向（第 10 节）。
- 2026-12-07：来自项目目录的技能与其他技能一样，名字与描述自动写进 `act` 的说明；克隆来的仓库因此能往模型上下文里放文字（“可以，接受”）。
- 2026-12-07：CXP v2 删除 `execute` 的 `labels`（“删掉吧”）。
- 2026-12-07：每个操作作用于恰好一个句柄，句柄不作普通参数，文档与线上字段不用“接收者”一词；CXP 节点在 LATTICE 中只用一个名字，`hello_ok` 去掉 `display_name`（“我认为可以”）。
- 2026-12-08：执行器拆成两层：CXP 网关只管节点，像 `lattice-llm` 一样由 `lattice-server` 直接依赖；`act` 执行器在 `lattice-server` 中实现 `ToolExecutor`，以子进程启动 `lattice-act`，`lattice-server` 不依赖 `lattice-act`（“ok”）。
- 2026-12-10：节点与会话解耦（“节点是节点，会话是会话”）：会话不经工作区路径、也不经 agent profile 选择节点，而在会话设置中保存节点名单；新会话的默认名单在 `~/.lattice/nodes.toml` 的 `default`（“给 default”）；节点监听 `~/.lattice/nodes/<名字>.sock`，名字只在套接字的文件名里定义一次；去掉会话的工作区绑定另立 ADR（“另立 ADR”），即 ADR 0017；项目内的 profile 随之不再读取（“只读全局 profile”）。

决策各节的方向在 2026-12-03 至 12-06 的逐题问答中经维护者确认；上限数值、投影形状等细节由本 ADR 补充。

### 外部事实

以下于 2026-12-03 至 12-04 核对。

| 事实 | 出处 |
| --- | --- |
| Agent Skills：技能是含 `SKILL.md` 的目录，frontmatter 必填 `name`（至多 64 个字符，小写字母、数字与连字符，与目录同名）与 `description`（至多 1024 个字符）；按“名字与描述、正文、附属文件”三层渐进加载；客户端扫描用户级目录与项目内的 `.agents/skills/`，项目内的技能可能不可信 | <https://agentskills.io/specification>、<https://agentskills.io/client-implementation/adding-skills-support> |
| `starlark` 0.14.2 的堆用 `bumpalo` 分配，`bumpalo` 的块经全局分配器取得；`starlark` 自带的堆上限与取消检查只是尽力而为 | `starlark` 0.14.2 `src/values/layout/heap/arena.rs`、`bumpalo` 3.20 的 `new_chunk`；[lancet `act` 合同的解释器一节](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/architecture/lancet-node/act.md#解释器) |
| 原生进程运行 Starlark 脚本约 6 ms，预编译的 WASM 组件约 12 ms，均含进程启动 | [lancet ADR 0002 已核实的事实](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/adr/0002-lancet-node-api-tools-and-act.md#已核实的事实) |

## 决策

### 1. CXP：LATTICE 持有的节点协议

| 术语 | 含义 |
| --- | --- |
| CXP 节点 | 经 CXP 向 LATTICE 提供操作的外部进程，例如 `lancet-node`。本仓库的“节点”已指会话树节点，所以文档中总写“CXP 节点” |
| CXP 挂载 | 一轮中使用的一个 CXP 节点：开轮时按会话设置中的节点名连接、核对并冻结（第 2、3 节）。挂载名就是节点名，也是脚本中的同名全局对象。本仓库的“挂载”已指 IM 组件的挂载，所以文档中总写“CXP 挂载” |
| 操作 | CXP 节点在一种句柄上声明的方法；每次调用作用于该节点授予的一个句柄 |
| 子调用 | `act` 脚本经句柄方法发出的一次操作调用，即一次 CXP `execute` |
| CXP 网关 | LATTICE 中与 CXP 节点交互的一层（`lattice-cxp-gateway`）：读取 `nodes.toml` 的默认名单，每轮连接与核对节点，发出 `execute` 与 `cancel`，断线后对账 |
| `act` 执行器 | LATTICE 的生产 `ToolExecutor`（`lattice-server`）：向模型提供 `act`，启动 `lattice-act`，把子调用交协调层记录后经 CXP 网关分发 |

- CXP 以 lancet-protocol v1 的模型为核心：`node_id`、`catalog_digest`、按调用身份的严格零重放、围栏、五种结局（Succeeded、Failed、Cancelled、Deadline、Indeterminate）、回执，以及 `settle_grace_ms` 内结算与对账，节点一侧的语义不变。技能经 CXP 节点接入（第 9 节），不进入协议核心。
- 传输与帧沿用 v1：Unix 域套接字；4 字节大端长度前缀，后接 UTF-8 JSON，单帧负载至多 8 MiB；请求带 `request_id` 多路复用。
- LATTICE 后台经 CXP 网关作为唯一的 CXP 客户端。CXP 节点由用户的 systemd 用户服务托管，网关只连接，不启动。

v2 相对 lancet-protocol v1 的变化：

| 项 | v1 | v2 |
| --- | --- | --- |
| 对模型的工具 | 节点在 `describe` 中给出 `act` 一个工具 | 节点给出操作声明；`act` 由 LATTICE 提供（第 4 节） |
| `hello_ok` | 带节点配置中的 `display_name` | 去掉 `display_name`：节点的名字是套接字的文件名（第 2 节），身份是 `node_id` |
| `describe` | `tools`（带 `input_schema`）与环境简述 | 操作声明、记录类型、环境简述（目录句柄带真实路径）、节点私有路径与技能索引 |
| 调用身份 | 槽位的 `invocation_id` | `call_id = { invocation_id, ordinal }`：`act` 槽位的 InvocationId 加子调用序号 |
| `execute` | `tool` 与 `arguments` | `handle`（这次操作作用的句柄名）、`method` 与 `arguments`；`arguments` 只含普通值 |
| `labels` | `execute` 带调用方的不透明记账标签，节点原样写入回执 | 删除。没有读取方；调用属于哪个会话、哪一轮，由 `call_id` 中的 `invocation_id` 在会话库中查到 |
| 回执 | 带 `steps: [{tool, outcome}]` | 去掉 `steps`：一次 `execute` 就是一次操作 |
| 调用方的等待 | 等满 `remaining_ms + settle_grace_ms` 加传输余量，仍无回复时对账；查得 `Pending` 时再等 `settle_grace_ms` 重查 | 每个在途调用一个结算期限 `T + settle_grace_ms`，回复、重连与对账都在期限内完成（第 5 节） |
| `MAX_OUTPUT_LIMIT` | 8,372,092 字节 | 按 v2 成功回复的包装重新计算：帧上限减去回执摘要上限（16 KiB）与固定包装 |

```text
Request（tag = "type"）:
    hello    { supported_versions }
  | describe
  | execute  { call_id, catalog_digest, handle, method, arguments, remaining_ms, output_limit }
  | cancel   { call_id }
  | receipt  { call_id }

Response（tag = "type"）:
    hello_ok          { version, node_id, capabilities: { settle_grace_ms, receipt_retention_ms } }
  | hello_unsupported { supported_versions }      # 没有共同版本；节点随即关闭连接
  | describe_ok       { catalog_digest, environment_summary, private_paths, ops, records, skills }
  | execute_result    { outcome }                 # ExecuteOutcome 同 v1，回执摘要去掉 steps
  | rejected          { code, message }
  | cancel_ok
  | receipt_result    { lookup }                  # ReceiptLookup 同 v1

CallId     = { invocation_id: UUID 字符串, ordinal: u32 }
Handle     = { name, kind, effects, modes, attributes, path? }   # 同 v1，另有 path：目录句柄的真实路径
OpDecl     = { handle_kind, method, docs, params: [{ name, ty }], returns, effects }
             # handle_kind：操作作用的句柄种类；effects：可能产生的 effect 种类
RecordDecl = { name, docs, fields: [{ name, ty, docs }] }
Ty         = bool | string | int | float | option<Ty> | list<Ty> | record<名字>
returns    = unit | Ty | result<Ty?>              # result 的错误一律以 ToolError 交回
SkillEntry = { name, description, handle, path }  # path：SKILL.md 相对句柄根的路径
```

`describe_ok` 用下面三种类型告诉 LATTICE 节点提供哪些操作：

| 类型 | 含义 | LATTICE 的用途 |
| --- | --- | --- |
| `OpDecl` | 操作声明：操作作用于哪种句柄、方法名、参数与返回值的类型、可能产生的 effect 种类。例如 lancet 的 `list`：作用于 `ReadDir`，参数为 `path: string` 与 `missing_ok: option<bool>`，返回 `result<option<list<record<entry>>>>` | 渲染 `act` 说明中的方法签名；静态检查方法名、参数名与参数类型 |
| `RecordDecl` | 记录类型声明：参数或返回值中用到的具名结构及其字段，例如 `entry { name: string, is_dir: bool, is_link: bool }` | 渲染说明中的记录类；脚本中的记录是可点取字段的 `struct`，字段名在静态检查时核对 |
| `Ty` | 参数、记录字段与返回值可用的值类型 | 静态检查，以及 JSON 值与 Starlark 值之间的转换 |

`docs` 是可省略的说明文字。lancet 取自 API 工具 WIT 声明中的文档注释；参数没有单独的说明，写在操作的说明里。LATTICE 把它渲染为存根中的文档字符串，模型据此知道方法做什么、参数怎么用。

- 每个操作作用于恰好一个句柄：`handle_kind` 声明它作用的句柄种类，`execute` 的 `handle` 给出这一次作用的句柄名，脚本中写作 `<节点名>.<句柄>.<方法>(…)`（第 4 节）。参数与返回值只含普通值。
- 类型集合沿用 lancet 的封闭类型，去掉句柄类型；句柄种类是节点自定的字符串。
- `catalog_digest` 覆盖操作声明、记录类型、环境简述与当前授权，不覆盖技能索引与私有路径。
- 受理检查、调用记录账本、围栏、回执保留与对账的规则同 v1，以 `call_id` 为键。
- 精确形状由 CXP 合同与 `lattice-cxp` 的线上形状快照规定（第 12 节）。

版本：

- CXP 版本号为 `2`，接续 lancet-protocol v1。LATTICE 与每个 CXP 节点的每个构建只支持一个版本，`hello` 的版本列表只列这一个；不做多版本协商，也不做兼容层。
- 没有共同版本时，节点回 `hello_unsupported` 后关闭连接，提交按配置错误拒绝，诊断写明节点名与双方的版本。`hello` 与 `hello_unsupported` 的形状跨版本不变。v1 节点直接关闭连接，诊断写明它在握手时关闭了连接。
- 版本变化时，LATTICE 与全部 CXP 节点一起升级、重启。

### 2. 会话选用 CXP 节点

CXP 节点是用户运行的进程，监听约定目录中的一个套接字。会话在会话设置中保存要用的节点名；工作区路径与 agent profile 都不参与选择。

| 事项 | 位置 | 内容 |
| --- | --- | --- |
| 节点的套接字 | `~/.lattice/nodes/<名字>.sock` | 节点监听它；文件名去掉 `.sock` 就是节点名 |
| 会话选用的节点 | 会话设置的 `node_names` | 节点名列表 |
| 新会话的默认节点 | `~/.lattice/nodes.toml` 的 `default` | 可选；整个文件只有这一个键 |

```toml
# ~/.lattice/nodes.toml
default = ["lancet", "notes"]
```

节点名与套接字：

- 节点名由 1–32 个小写字母、数字或下划线组成，以字母开头；不得是 Starlark 关键字，也不得与 `act` 全局环境中的内置名称重名。解析函数与保留名清单在 `lattice-cxp`，`configure`、CXP 网关与节点实现共用；`lattice-act` 的测试核对解释器的全局名都在清单中。
- 节点名是 CXP 节点在 LATTICE 中唯一的名字，也是脚本中的同名全局对象；CXP 节点经 `hello_ok` 只报告身份 `node_id`，用于冻结目录与重连核对（第 3 节）。名字只出现在套接字的文件名里，同一目录中文件名唯一，不会重名。
- 套接字路径是 `$HOME/.lattice/nodes/<名字>.sock`，由 `lattice-cxp` 中的一个函数从 `HOME` 与节点名算出，CXP 网关与节点实现共用。路径以 `HOME` 为根，配置目录也是如此；不用 XDG 状态根，因为节点是 systemd 用户服务，后台可能由 TUI 在登录 shell 中拉起，两边的 `XDG_STATE_HOME` 不一定相同。
- 节点启动时以权限 `0700` 创建 `nodes/` 目录（`~/.lattice` 不存在时同样创建）。同名节点同一时间只能运行一个：节点先对 `nodes/<名字>.lock` 取独占锁，取不到时报错退出；取到后删除同名的旧套接字再绑定。CXP 网关连接前核对：目录与套接字的属主都是当前用户，目录不可被同组或其他用户写入；连接后经 `SO_PEERCRED` 核对对端 UID 等于当前有效 UID，做法同 `api.sock`。任一项不符，提交按配置错误拒绝。

会话设置中的 `node_names`：

- `node_names` 是[会话设置](../architecture/session/settings.md)的一个字段，与 `model`、`effort` 一样经 `configure` 设置：节点名最多 16 个，不得重复，存入时按名字排序，同一集合只对应一个设置版本。
- `configure` 只检查名字的写法与个数；节点是否存在、能否连上，开轮时检查（第 3 节），与 provider 的凭据相同。
- 取值规则：

| 请求 | `node_names` |
| --- | --- |
| `configure(New)` 给出 `node_names`（可为空数组） | 取请求的值，不读 `nodes.toml` |
| `configure(New)` 未给出 | 取 `nodes.toml` 的 `default`；文件不存在或没有该键时为空 |
| `configure(Existing)` 未给出 | 保持 |
| `configure(Existing)` 给出 | 替换，从下一轮起生效 |

- agent profile 不选择 CXP 节点，换 agent 不改变 `node_names`。
- 入口：`lattice tui` 与 `lattice run` 增加 `--nodes a,b`，给出空值表示不用节点；IM 发起的轮次以 `im/config.toml` 中 `[telegram]` 的可选键 `nodes` 为准，写了（含空数组）就用它，没写取 `default`，不按发送者区分，发送者已由白名单限定。

`nodes.toml`：

- 只在 `configure(New)` 需要默认值时读取，开轮不读；改动只影响此后新建的会话。CXP 网关不缓存它，每次按当前内容解析，与 `providers.toml` 相同。
- 只有键 `default`（节点名数组），可省略。未知键、类型错误、非法或重复的节点名、超过 16 个，按配置错误拒绝，诊断写明文件、键与行号。文件至多 64 KiB。
- 属主与权限按全局 agents 目录的规则检查（[配置来源与后台启动](../architecture/session/acceptance.md#配置来源与后台启动)），不自动修改。
- 节点的定义与选择只来自用户目录 `~/.lattice`（可信）与会话设置；项目目录随仓库检出、不可信，其中的文件不参与。

### 3. 开轮：连接、核对与冻结

协调层的流程不变：`open_turn` 在接受事务之前给出本轮的 `TurnTools`，目录随接受事务冻结。`open_turn` 的第二个参数由工作区改为接受事务所用的那份会话设置中的 `node_names`。`act` 执行器经 CXP 网关准备目录：

```text
act 执行器.open_turn(session, node_names):
    期限 := 现在 + 10 秒                               # 整个准备阶段共用
    mounts := 网关.open(node_names, 期限)              # 拒绝原样上报
    if mounts 为空: → 空目录
    desc := lattice-act 渲染的 act 说明                 # 各 CXP 挂载的句柄、方法与类型，加技能索引
                                                       # 到期仍未渲染完 → SIGKILL 该进程，拒绝
    → TurnTools { specs: [act], mounts }

网关.open(node_names, 期限):                           # 每一步至多等到期限，到期 → 拒绝
    for name in node_names:
        核对 nodes/ 目录与 <name>.sock 的属主和权限      # 不符 → 拒绝
        连接 ~/.lattice/nodes/<name>.sock              # 失败 → 拒绝
        核对对端 UID                                    # 不符 → 拒绝
        hello                                          # 没有共同版本 → 拒绝
        describe                                       # 形状校验不通过（含技能索引超限）→ 拒绝
    for 任意两个不同的 CXP 挂载 A、B:
        if A 的某个目录句柄路径与 B 的目录句柄路径或私有路径相同或互为祖先: → 拒绝
    for 每个 CXP 挂载的每个目录句柄:
        if 它与 LATTICE 的配置目录或状态根相同或互为祖先: → 拒绝
    → 本轮的 CXP 挂载：各自的连接、node_id、catalog_digest 与 describe 结果
拒绝：关闭本轮已建立的连接；提交在接受前被拒，配置错误写明节点名、路径或停在哪一步，以及原因
```

- 路径按真实路径、以路径分量比较：`/x/a` 与 `/x/ab` 不重叠。同一 CXP 节点内的重叠由节点自己检查。
- `act` 的 `ToolSpec`：名字为 `act`；`input_schema` 只含字符串字段 `script`；`description` 是渲染结果；`tool_identity` 是 CXP 版本与各 CXP 挂载 `{ name, node_id, catalog_digest }` 的规范 JSON。目录随接受事务冻结，所以每一轮用到的节点实例与目录都记在会话库里。
- 任一 CXP 挂载不可用时整轮拒绝，不静默去掉它；会话设置中的节点名没有对应的套接字，同样按连不上拒绝。
- 每个 CXP 挂载在一轮中用一条连接：开轮时建立；开轮被拒时随即关闭，开轮成功后归这一轮的 `TurnTools`，随它释放而关闭，提交在接受前因其他原因被拒时也是如此。断开后按第 5 节重连；重连时 `node_id` 必须与开轮时相同，不同时按连不上处理。
- 准备期限：准备期间协调层一直持有会话执行锁，Turn deadline 要到接受之后才开始计时，所以准备阶段另有期限，自 `open_turn` 开始 10 秒。各 CXP 挂载的连接、`hello`、`describe` 与说明渲染共用这个期限；节点接受连接后不回复时，提交到期被拒，锁随之释放。
- 准备期间的取消：取消载体在准备之前已经建立（[取消与退出](../architecture/session/recovery.md#取消与退出)），准备照常进行，至多到期限为止。准备成功时，轮次接受后在第一次模型请求之前看到取消，以 Cancelled 关闭，与接受前到达的其他取消相同；准备失败时提交被拒。

### 4. `act`：模型唯一的工具

有 CXP 挂载的轮次，模型只看到一个工具 `act`，输入是一段 Starlark 脚本。全局环境中每个 CXP 挂载是一个同名对象，句柄是它的属性，操作是句柄的方法：

```python
cfg = lancet.work.read("Cargo.toml", missing_ok = True)
lancet.work.edit("src/lib.rs", "OldSymbol", "NewSymbol")
notes.journal.write("lattice.md", "OldSymbol 已改名为 NewSymbol\n")
return {"has_cfg": cfg != None}
```

`lancet` 与 `notes` 是第 2 节示例中的两个 CXP 挂载，`work` 与 `journal` 是它们各自授予的可写目录句柄。

- 解释器设定与全局环境沿用 lancet `act` 的规则：`starlark` 0.14，允许顶层语句，不允许 `load` 与 f-string；内置扩展 `Json`、`SetType`、`StructType`、`Map`、`Filter`、`Print`，另有 `sum`、`regex` 与文本视图 `text`；不提供 `dir`、`getattr`、`hasattr` 与 `type`。细则移入本仓库的 `act` 合同。
- 说明：`lattice-act` 由各 CXP 挂载的操作声明与解释器的内置类型渲染 `.pyi` 类型存根，类型名按节点名限定，不同节点的同名类型互不冲突；末尾附技能索引（第 9 节）。
- 静态检查：在执行第一条语句之前，拦下未定义的名字、句柄上不存在的方法（例如对只读目录调用写方法）、参数名错误、缺少参数、类型错误与字段名拼写错误。类型在静态检查时未知的值上的这类错误，求值到该处时失败，不发出子调用。
- 快速失败：不提供通用的 `try / except`。子调用没有成功时，脚本在调用处中止；可容忍的情形由操作自己的窄参数表达，例如 `missing_ok`。
- 交回载荷 `content` 为 `{"value": <return 值>, "printed": <print 缓冲>}`，紧凑 JSON 至多 65,536 字节（`MAX_TOOL_CONTENT_BYTES`），等于上限时成功。
- 每次 `act`，`act` 执行器以子进程启动一个 `lattice-act`，经它的 stdin 与 stdout 通信，帧格式同 CXP，消息类型在 `lattice-cxp` 中。`lattice-act` 与 `lattice-daemon` 装在同一目录、来自同一构建；后台启动时核对它的构建身份，不符时有 CXP 挂载的提交按配置错误拒绝。

```text
执行器 → lattice-act:  describe { mounts }          # 开轮时；lattice-act 回 description { text } 后退出
                       run { script, mounts }        # 每次 act
lattice-act → 执行器:  call { mount, handle, method, arguments }
执行器 → lattice-act:  result { value } | error { ToolError }
lattice-act → 执行器:  done { Succeeded { content } | Failed { error } }
```

- 解释器单线程，一次 `act` 同一时刻至多一个子调用在途。

```text
act 的结局:
    if arguments 不是只含字符串字段 script 的对象:
                                      Failed(invalid_arguments)        # 不启动 lattice-act
    elif 某个子调用经对账仍不确定:    Indeterminate                    # 停止批次
    elif 取消标志已触发:              Cancelled
    elif 本轮 deadline 已到:          Deadline
    elif 某个子调用的返回数据不可取:  Failed(result_unavailable)       # 回执已过期，见第 5 节
    elif lattice-act 超出内存上限:    Failed(memory_limit_exceeded)
    elif lattice-act 异常退出:        Failed(act_runtime_error)        # 诊断写明退出状态
    elif 脚本正常 return:
        content 不超过上限 → Succeeded(content)，否则 Failed(output_limit_exceeded)
    else:                             Failed(script_error)
        # 解析或静态检查失败、运行期错误、fail()、子调用没有成功、超出子调用上限
```

- 取消、deadline、不确定与返回数据不可取时，`act` 执行器向 `lattice-act` 发 `SIGKILL`。
- `script_error` 的消息写明出错的行；由子调用引起时，另写明子调用的序号、方法与它的 `ToolError`。

### 5. 子调用：先记录，再分发

```mermaid
sequenceDiagram
    participant C as 协调层
    participant E as act 执行器
    participant A as lattice-act
    participant G as CXP 网关
    participant N as CXP 节点
    C->>E: execute(StartedInvocation, act, script, cancel, deadline, subcalls)
    E->>A: 启动进程，run
    loop 每次句柄方法调用
        A->>E: call { mount, handle, method, arguments }
        E->>C: subcalls.dispatch
        C-->>E: Dispatched 已提交，序号 k
        E->>G: call，call_id 为 (InvocationId, k)
        G->>N: execute
        N-->>G: execute_result
        G-->>E: 结算结果（LATTICE 的类型）
        E->>C: subcalls.settle
        C-->>E: Settled 已提交
        E->>A: result 或 error
    end
    A->>E: done
    E-->>C: ToolOutcome
    C->>C: 写入槽位 Terminal
```

- 序号在一次 `act` 内从 0 起连续编号；`call_id` 为 `(act 槽位的 InvocationId, 序号)`。
- 子调用记录存在 `act` 的槽位里，按序号排列，就像尝试存在 Step 里。它没有自己的 InvocationId，不进 InvocationId 索引，ContextOp 不能指向它。
- 子调用记录的阶段只前进：

| 阶段 | 写入内容 | 停在这里时的结论 |
| --- | --- | --- |
| `Dispatched` | 序号、节点名、句柄与方法；参数规范 JSON 的预览（按 UTF-8 字符边界截到 1 KiB）与完整字节数 | 结果未知 |
| `Settled` | CXP 结局；返回数据：Succeeded 带 `content` 的字节数（`content` 交给脚本，不保存），Failed 带 `ToolError`，回执已过期时记为不可取；已知的 effect 条目及其完整性：完整、截断或不可取（第 7 节） | 记录的结局 |

- CXP 网关把回执中的字段逐项转为 LATTICE 自己的类型，会话库只保存这些类型，不保存协议原文；CXP 升版不因此升会话库格式。
- `act` 执行器先经协调层提交 `Dispatched`，再经网关发 `execute`；提交 `Settled` 之后，才把结果交回脚本。两次写入都是必要收尾，不受 Turn deadline 约束；写入失败按[事务失败](../architecture/session/concurrency.md#事务与一致性)处理，`act` 执行器随即结束 `act`，不再分发。
- 每次 `act` 至多 256 个子调用。第 257 次不分发、不记录，脚本在该处中止，`act` 以 `script_error` 失败，消息写明超出子调用上限。
- 子调用记录与槽位终态的一致性由会话库保证，提交与读取都按下列条件检查：
  - 只有 `Started` 的槽位接受 `Dispatched` 与 `Settled` 的提交；`Registered` 的槽位没有记录；
  - 序号从 0 起连续；追加新记录时，前一条已是 `Settled`；
  - 终态不是 `Indeterminate` 时，全部记录都是 `Settled`。

  提交不符时被拒绝；读取时发现不符，按存储损坏处理。
- 写入量：会话库按 Step 整块保存，每次提交重写整个 Step（回复、各槽位与它们的记录），每个子调用提交两次。按上限估算（未实测）：参数预览至多 1 KiB，effect 条目至多 16 KiB（回执摘要的上限），单条记录约 17 KiB；失败的那条另带 `ToolError`，一次 `act` 至多一条失败。256 个子调用、每条取上限时，一次 `act` 累计重写约 1.1 GB；每条约 1 KiB 时约 67 MB；几十个子调用、每条几百字节的典型情形为 MB 级。第 13 节阶段 2 的验证加一个 256 次子调用的基线（每次提交的耗时与写入字节）；基线不可接受时，先收紧存储侧上限，例如让保存的 effect 条目与第 7 节投影的 64 KiB 对齐，记录存放在槽位内的结构不变。
- 每次 `execute`：`remaining_ms` 为本轮 deadline 的剩余时间；`output_limit` 为 `MAX_OUTPUT_LIMIT`；`catalog_digest` 为开轮时冻结的值。
- 网关与 `act` 执行器都不重发子调用。

中断与对账：每个在途子调用只有一个结算期限，按网关的单调时钟计。节点承诺在预算耗尽、收到 `cancel` 或连接断开之后的 `settle_grace_ms` 内结算，所以期限从三者中最早发生的一个算起：

```text
结算期限 = T + settle_grace_ms
    T：本轮 deadline、网关发出 cancel 与网关发现连接断开三者中最早的时刻
    settle_grace_ms：该节点在 hello_ok 中报告的值；节点按自己最坏的结算耗时报告，余量含在其中
```

| 情形 | 动作 |
| --- | --- |
| 取消标志触发 | `act` 执行器让网关对在途子调用发 `cancel` |
| 到达本轮 deadline | 节点在 `remaining_ms` 耗尽时自行停止，网关不另发请求 |
| 连接断开 | 节点按取消处理在途调用；网关重连、核对 `node_id`、查询 `receipt` |
| 两次子调用之间取消或到达 deadline | `act` 执行器直接结束 `act`，没有在途子调用 |

网关按下面的规则得出子调用的结算，最迟在结算期限到时得出：

```text
execute_result                                  → 其中的结局、返回数据与回执摘要
rejected { CatalogMismatch | InvalidRequest }   → Failed，确定未执行
rejected { DuplicateInvocation }                → 查询 receipt
receipt → NeverExecuted                         → Failed(not_executed)，确定未执行
receipt → Settled { receipt }                   → 回执中的结局与返回数据；effect 按回执摘要的规则截取
receipt → Expired { outcome }                   → 结局种类；返回数据与 effect 不可取
receipt → Pending                               → 期限之前重查
期限到时仍没有结算（没有回复、Pending、连不上或 node_id 不同）
                                                → Indeterminate，act 随之为 Indeterminate
```

- `Expired` 表示回执在对账之前已过节点的保留期，只剩结局种类。子调用按这个结局写入 `Settled`，返回数据与 effect 都记为不可取。结局为 Succeeded 或 Failed 时，脚本等待的返回值或原错误已不存在：`act` 执行器结束脚本，`act` 以 `result_unavailable` 失败，消息写明子调用的序号、方法、结局种类与回执已过期。其余结局按第 4 节的规则处理。
- 后台在 `act` 中途退出时，已提交的记录照常可读；`Dispatched` 而未 `Settled` 的子调用读作结果未知，槽位按现有规则读作 `Indeterminate(NoResult)`。不事后补查（第 14 节）。

### 6. 槽位结局：一套规则

协调层为执行器返回的每一种结局写入 `Terminal`，没有例外：

| `ToolOutcome` | 槽位结局 | 批次 |
| --- | --- | --- |
| `Succeeded(value)` | Succeeded | 继续 |
| `Failed(ToolError)` | Failed | 继续 |
| `Cancelled` | Cancelled（新增） | 停止，Step 以 `Stop { Cancelled }` 关闭 |
| `Deadline` | Deadline（新增） | 停止，Step 以 `Stop { Deadline }` 关闭 |
| `Indeterminate` | `Indeterminate(Reported)` | 停止，Step 以 `Stop { InvocationIndeterminate }` 关闭 |

- `Cancelled` 与 `Deadline` 表示执行器已经结算这次调用。`act` 只在全部子调用都已结算时返回它们，否则返回 `Indeterminate`。
- 外部效果：有子调用记录的槽位以记录为准，effect 完整的子调用只发生了记录中的条目，其余子调用在已知条目之外可能还有（第 7 节）；没有子调用记录的槽位，Succeeded、Failed、Cancelled 与 Deadline 都是“可能已发生”。
- `IndeterminateCause` 只剩 `NoResult` 与 `Reported`，删除 `Cancelled`。`Registered` 读作 NotExecuted、`Started` 读作 `Indeterminate(NoResult)` 的规则不变。
- [执行中 Step 的停止原因](../architecture/session/steps.md#执行中-step-的停止原因)的第一步改为：按片段顺序找第一个停止批次的终态，Cancelled 得到 `Cancelled`，Deadline 得到 `Deadline`，`Indeterminate(Reported)` 得到 `InvocationIndeterminate { invocation_id }`。
- 到达 deadline 或取消之后，等待在途子调用结算至多用 `settle_grace_ms`（第 5 节的结算期限）。之后写入的 `Settled` 与槽位终态是必要收尾，不受 deadline 约束，耗时另计。

执行器契约（修订 ADR 0009 第 2 节）：

```text
ToolExecutor::open_turn(session_id, node_names) -> TurnTools      # node_names：会话设置中的节点名，取代原来的工作区参数
TurnTools::execute(started, name, arguments, cancel, deadline, subcalls) -> ToolOutcome
subcalls.dispatch(子调用的开始) -> 序号      # 协调层追加记录并提交后返回
subcalls.settle(序号, 子调用的结算)          # 协调层补全记录并提交后返回
```

- 执行器仍不直接写会话库，也不重试：两次写入都由协调层提交。提交返回之前，执行器不发出该子调用，也不把结果交回脚本。
- `open_turn` 只接收节点名：`act` 执行器按节点名工作，测试假执行器不使用该参数。
- 测试假执行器不产生子调用；它返回的 `Cancelled` 与 `Deadline` 同样写入终态。

### 7. 模型投影与显示

- 没有子调用记录的槽位，投影规则不变，另加两条固定文案：Cancelled 为 `{"outcome":"cancelled"}`，Deadline 为 `{"outcome":"deadline"}`；Indeterminate 的 `cause` 取 `no_result` 或 `reported`。
- 有子调用记录的槽位，投影为 `{"content": R, "effects": E}`。R 是按上一条规则得出的投影：Succeeded 的值、Failed 的 `{"error": …}` 或固定文案。E 由子调用记录派生，不存储：

```text
E = 按序号列出子调用，effect 确定完整且为空的除外:
    { "call": "<节点名>.<句柄>.<方法>",
      "effects": [ { "handle", "kind", "changes": [ { "target", "action", "residue" } ] } ],   # 已知条目，可能为空
      "incomplete": "<原因>" }                                                               # 只在不完整时出现
```

| `incomplete` | 条件 | `effects` 列出 |
| --- | --- | --- |
| `indeterminate` | 记录停在 `Dispatched`，或结局为 Indeterminate | 已知的条目 |
| `truncated` | 回执摘要被截断 | 摘要保留的条目 |
| `unavailable` | 节点的回复没有附回执摘要，或对账时回执已过期 | 空列表 |

- 有 `incomplete` 时，实际的 effect 可能多于列出的条目。几个条件同时成立时，取表中靠前的一个。
- 确定未执行的子调用（`rejected` 的 `CatalogMismatch` 与 `InvalidRequest`，回执查得 `NeverExecuted`）effect 完整且为空。
- E 不含 `diff`。E 的紧凑 JSON 超过 65,536 字节时，按序保留放得下的条目，末尾加 `{"omitted": <条目数>}`。
- ContextOp：`ReplaceToolResult` 只替换 R，且只适用于结局为 Succeeded 或 Failed 的槽位；Cancelled、Deadline 与 Indeterminate 的 R 是固定文案、没有载荷，与现行的 NotExecuted 一样不可替换（`ContextError::ToolResultNotReplaceable`）。E 不受任何 ContextOp 改写，只随整次调用一起移出（`OmitInvocation`，或整步的 `OmitNode` 与 `ReplaceStep`）。R 与 E 的说法不一致时以 E 为准，它来自不可变的子调用记录。
- provider 的错误标记仍只用于 Failed。
- 显示：Step 条目带各槽位的子调用记录，每次记录提交后整条重推，观察者变慢时只少收中间版本（[ADR 0008 第 3 节](0008-backend-api-commands-view-queries.md#3-视图按会话推送现在是什么)、[第 5 节](0008-backend-api-commands-view-queries.md#5-大小交给连接层)）。TUI 在 `act` 的工具块下按序号逐行显示子调用，写作 `<节点名>.<句柄>.<方法> <参数预览> · <状态>`，状态规则同[工具行](../architecture/tui/transcript.md#正文与工具行)；子调用下列出已知 effect 的 `<action> <target>`，不完整时另起一行写明原因。实时观察与重新打开看到同一份条目。

### 8. `lattice-act` 的约束

`lattice-act` 是纯计算进程：

| 约束 | 规则 |
| --- | --- |
| 系统调用 | 启动后、读取管道之前，设置 `no_new_privs` 并装入 seccomp 白名单：只允许对已打开的 fd（stdin、stdout、stderr）读写、内存的分配与释放、退出，以及运行时必需的少数调用；打开文件、建立套接字、创建进程或线程、exec 都会使进程被杀。白名单的精确列表由合同规定 |
| 内存 | 计数的 `#[global_allocator]`：存活分配合计至多 128 MiB（134,217,728 字节），与 lancet 原 WASM 解释器的上限相同。超出时拒绝这次分配，向 stderr 写一行固定文字，以专用退出码 `_exit`；这条路径本身不分配内存 |
| 时间 | deadline 与取消由 `act` 执行器发 `SIGKILL`；白名单保证它始终是单个进程 |
| 停机与回收 | `lattice.service` 设 `KillMode=mixed`：停机时 systemd 只向后台主进程发 SIGTERM。后台排空期间，`lattice-act` 照常运行，由 `act` 执行器在 `act` 结束、取消、deadline 或写入失败时结束；后台退出后，systemd 以 SIGKILL 回收 cgroup 中残留的 `lattice-act` |

- 不设 cgroup，不设 rlimit。`lattice.service` 只增加 `KillMode=mixed`：默认的 `control-group` 在停机时同时向 `lattice-act` 发 SIGTERM，在途脚本立即以 `act_runtime_error` 结束，等不到后台[排空](../architecture/session/recovery.md#停止后台)。
- 计数的是请求的字节数，不是 RSS：碎片与二进制本身的占用不计入。
- 绕过分配器（直接 `mmap`）须先攻破解释器；即使如此，白名单仍禁止一切 I/O，最坏是耗尽内存。
- 白名单与 Rust 标准库、分配器和 `starlark` 的版本相关，漏掉的系统调用表现为进程被杀；测试在过滤器下运行真实脚本。

### 9. 技能

技能是 CXP 节点上的文件，按 Agent Skills 的三层渐进披露：

| 层 | 内容 | 怎样进入上下文 |
| --- | --- | --- |
| 1 | 名字与描述 | 节点在 `describe` 的 `skills` 中报告；`lattice-act` 把它们渲染进 `act` 的说明，标明来源节点与句柄 |
| 2 | `SKILL.md` 正文 | 模型在 `act` 中读取，例如 `lancet.skills.read("review/SKILL.md")` |
| 3 | 附属文件与脚本 | 按需读取；脚本经执行环境的 `run` 运行，只有输出进入上下文 |

- 节点怎样发现技能由节点实现决定（`lancet-node` 见 lancet ADR 0004）。
- 每个节点的 `skills` 紧凑 JSON 至多 16 KiB（16,384 字节）。超出时 `describe` 的形状校验失败，提交按配置错误拒绝，不截断。
- 技能索引不计入 `catalog_digest`：一轮中技能文件被修改，本轮的调用不受影响，新的索引从下一轮开轮起生效。
- LATTICE 不记录技能是否被“激活”：读到的正文是普通的 `act` 结果，ContextOp 照常适用。
- 技能可能来自项目目录；说明中的来源标注让模型知道它的出处。

### 10. 能力

CXP 不兼容 MCP，也不做 MCP 的适配。CXP 当前计划提供的能力：

| 能力 | 提供方式 |
| --- | --- |
| 调用节点的操作 | 模型在 `act` 脚本中经 `<节点名>.<句柄>.<方法>` 调用；签名有类型，求值前做静态检查（第 4 节） |
| 一次编排多个节点 | 一次 `act` 可以调用多个节点上的操作；节点由会话设置的 `node_names` 选定（第 2、3 节） |
| 逐次的 effect | 子调用先记录再分发，effect 由记录派生，进入会话事实与模型上下文（第 5、7 节） |
| 取消、截止与对账 | 每种结局都写入槽位终态；断连后经回执对账，不重放（第 5、6 节） |
| 技能 | 节点上的文件，三层渐进披露（第 9 节） |
| 文件与进程 | `lancet-node` 的 `fs.*` 与 `proc.*`：直接读写授权的目录，进程在每次调用新建的沙箱中运行（[lancet ADR 0003](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/adr/0003-direct-workspace-and-per-call-sandbox.md)） |
| 网络 | `lancet-node` 的 `http.fetch`，以及执行环境经代理出网：按域名白名单放行，每次外发记入回执（[lancet #9](https://github.com/Skyline10124/lancet/issues/9)） |

后续的发展方向，不在本 ADR 中设计：

- 远程服务的凭据：节点保存凭据，在请求时附上，工具与模型都看不到。
- 跨 `act` 的状态，例如一直开着的浏览器：需要状态的作用域与结束信号，并与 [lancet ADR 0002 否决的持久执行环境](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/adr/0002-lancet-node-api-tools-and-act.md#否决的方案)一起权衡。
- 第三方工具的安装：节点加载第三方构建的 API 工具。
- 非 HTTP 出网，例如直连数据库的 TCP 连接。

### 11. 接回清单

[ADR 0009 第 7 节](0009-remove-legacy-lancet-tool-executor.md#7-新-lancet-的接回边界)要求接回前决定的四件事：

| 事项 | 决定 |
| --- | --- |
| 父子槽位 | 不建子槽位。一次 `act` 是一个槽位；子调用是槽位内按序号排列的记录（第 5 节） |
| receipt 持久化 | 每个子调用的结局与 effect 取自回执摘要，转为 LATTICE 的类型存入子调用记录；完整回执留在 CXP 节点，按它的保留期清理 |
| 新工具配置节 | 会话设置的 `node_names` 保存会话选用的节点，`~/.lattice/nodes.toml` 只保存新会话的默认名单（第 2 节）；agent profile 不增加配置 |
| 会话库升版 | 一次：槽位结局增加 Cancelled 与 Deadline，删除 `IndeterminateCause::Cancelled`，槽位增加子调用记录，会话设置增加 `node_names`。登记的转换把 `Indeterminate(Cancelled)` 转为 Cancelled，其余槽位的子调用记录为空，每个会话设置的 `node_names` 为空数组。生产构建写入过的所有格式的库都没有工具槽位（生产注入 `NoTools`），只有测试假工具写入过它们。版本号在实施时按当时的最新版本递增 |

[ADR 0011 第 14 节](0011-im-gateway-inside-backend.md#14-工具)要求决定的 IM 工具规则见第 2 节。

### 12. 代码归属

| crate | 内容 | 依赖 |
| --- | --- | --- |
| `lattice-cxp`（新） | CXP v2 的线格式：帧编解码，五个操作的消息，结局、回执与回执摘要的构造和截断，操作声明与类型，技能索引条目，`catalog_digest`，形状校验与上限常量，节点名的解析与保留名清单，套接字路径函数，`CXP_VERSION`。另含 `act` 管道的消息类型，它们不属于 CXP，不计入版本 | 只依赖 `serde`、`serde_json` 与 `sha2`，不依赖其他 lattice crate |
| `lattice-act`（新，二进制） | Starlark 解释器与全局环境、静态检查、说明渲染、管道读写、计数分配器与 seccomp 白名单 | `lattice-cxp`、`starlark` 与 `regex` |
| `lattice-cxp-gateway`（新） | CXP 网关：`nodes.toml` 默认名单的解析，每轮的连接、目录与套接字的属主核对、对端 UID 核对、`hello` 与 `describe`，路径核对，`execute`、`cancel` 与回执对账，结果转为 LATTICE 的类型 | `lattice-cxp`、`lattice-conversation` 与 `lattice-store` |
| `lattice-server` | `act` 执行器，取代 `NoTools` 成为生产 `ToolExecutor`（`open_turn` 改接节点名）：经网关取得 CXP 挂载，以子进程启动 `lattice-act` 渲染说明与运行脚本，子调用的记录与分发，结局与 `SIGKILL`；`configure` 的 `node_names`：名字与个数的校验、默认值（经网关读取 `nodes.toml`） | 增加 `lattice-cxp-gateway` 与 `lattice-cxp`；不依赖 `lattice-act` |
| `lattice-conversation` | 结果载荷的两种新结局 Cancelled 与 Deadline，`IndeterminateCause` 删除 `Cancelled`；子调用记录的值类型，供会话库与投影共用 | 不变 |
| `lattice-session` | 槽位保存子调用记录并检查其与终态的一致性，会话设置保存 `node_names`，停止批次与停止原因的推导，格式升版与转换 | 不变 |
| `lattice-context`、`lattice-llm` | 投影：有子调用记录的槽位投影为 `{content, effects}`，两条新的固定文案；ContextOp 不改写 effects，上下文大小计入 effects | 不变 |
| lancet | `lancet-node` 改用 `lattice-cxp`，监听 `~/.lattice/nodes/<name>.sock`，`[node]` 增加 `name`（lancet ADR 0004） | 以 git 依赖固定到 lattice 的某个提交 |

门禁：

- 内部直接依赖：`lattice-cxp` 不得依赖任何内部 crate；`lattice-act` 只允许依赖 `lattice-cxp`；`lattice-cxp-gateway` 只允许依赖 `lattice-cxp`、`lattice-conversation` 与 `lattice-store`。
- 前端（`lattice-cli`、`lattice-local`、`lattice-tui`）不得依赖 `lattice-cxp-gateway`，与 `lattice-llm` 相同。
- 普通依赖闭包：`lattice-daemon` 的闭包中不得出现 `starlark` 与 `lattice-act`。
- 线上形状快照：`lattice-cxp` 维护自己的快照基线，与 `CXP_VERSION` 绑定，做法同 `lattice-ipc`（[线上形状快照门禁](../architecture/crates.md#线上形状快照门禁)）。

### 13. 实施顺序

| 阶段 | 仓库 | 内容 | 验证 |
| --- | --- | --- | --- |
| 1 | lattice | `lattice-cxp`：v2 类型、帧、摘要、形状快照与边界门禁；不改行为 | 单元测试：帧上限、形状校验（含技能索引上限）、摘要稳定、回执摘要截断、`MAX_OUTPUT_LIMIT` 的成功回复装得进一帧、节点名规则与套接字路径；`cargo xtask crate-boundary` |
| 2 | lattice | 逐步合入，每一步在会话没有选用节点时都不改变行为：会话库升版（含会话设置的 `node_names`）、投影与 TUI；`configure` 与 IPC 的 `node_names`；`lattice-act`；CXP 网关与 `nodes.toml`；`act` 执行器 | 测试假工具覆盖新结局与升版转换；`configure` 覆盖 `node_names` 的取值规则与默认名单；256 次子调用的基线（每次提交的耗时与写入字节，第 5 节）；`lattice-act` 在过滤器下运行真实脚本，覆盖内存超限的退出码与 `SIGKILL`；system harness 用本仓库测试专用的假 CXP v2 节点，覆盖开轮拒绝（版本、重叠、技能索引超限、准备超时）、子调用记录、取消、deadline、断连对账（含回执过期）与崩溃后的读出；`fast_daemon_install` 核对 unit 中的 `KillMode=mixed` |
| 3 | lancet | v2 节点（lancet ADR 0004）。与 LATTICE 端到端通过后合入；此前 lancet `main` 保持 v1 | 真实 `lancet-node` 与 LATTICE 的端到端 `act` |

### 14. 范围之外

- 后台崩溃或停机超时后补查未结算的子调用：`call_id` 与围栏已能支持事后查询，需要时另立 ADR。
- 审批、`seam` 的运行时拦截与跨 CXP 节点的污点追踪。
- 逐项记录 `proc.run` 子进程对可写目录的写入（lancet 的已知缺口）。
- 按槽位推送视图：先整条推，测出问题再优化。
- 去掉会话的工作区绑定（Session 记录的项目路径、项目绑定核对、项目内的 agent profile、IPC 与 IM 配置中的 `workspace`）：ADR 0017（提议中）。本 ADR 中节点的选择不依赖工作区。
- TUI 的节点选择面板（`/nodes`）：`--nodes` 与 `configure` 已能选择节点，面板后续再加。
- 合并两个仓库。
- 批次中无效调用（含本轮目录之外的工具名）的反馈与继续，以及统一的模型反馈文案：#220。
- Turn deadline 的粒度与模型输出上限的数值：#222。

## 归属

| 概念 | 状态持有者 | 规则执行者 | 只使用结果的组件 |
| --- | --- | --- | --- |
| CXP 线格式 | `lattice-cxp` | `lattice-cxp`：编解码、形状校验与摘要 | `lattice-cxp-gateway`、`lattice-server`、`lattice-act`、CXP 节点 |
| `describe` 的形状与上限 | `lattice-cxp` | `lattice-cxp`：形状校验与大小上限（含技能索引） | CXP 网关 |
| `act` 管道的消息 | `lattice-cxp` | `lattice-cxp`：编解码 | `act` 执行器、`lattice-act` |
| 节点名与套接字路径 | `lattice-cxp` | `lattice-cxp`：名字的解析与保留名清单，路径函数 | `configure`、CXP 网关、CXP 节点 |
| 同名节点的唯一性 | `nodes/<名字>.lock` 上的独占锁 | CXP 节点：启动时取锁，取不到则退出 | 无 |
| 会话选用的节点 | 会话库中的会话设置（`node_names`） | `configure`：名字与个数的校验、默认值、替换 | `act` 执行器（开轮）、视图、TUI |
| 新会话的默认节点 | 用户维护的 `~/.lattice/nodes.toml` | CXP 网关：解析与校验 | `configure` |
| 本轮与 CXP 节点的连接 | 本轮的 CXP 挂载（`TurnTools` 持有） | CXP 网关：目录与套接字的核对、建立、握手、重叠检查、重连与核对 `node_id` | `act` 执行器 |
| 本轮工具目录 | 会话库配置表中冻结的目录 | `act` 执行器：组装 `act` 的 `ToolSpec` | 协调层、模型请求 |
| `act` 说明的渲染 | 随本轮工具目录冻结 | `lattice-act` | `act` 执行器 |
| 脚本求值 | 每次 `act` 一个 `lattice-act` 进程 | `lattice-act`：静态检查、求值与内存上限 | `act` 执行器 |
| `lattice-act` 进程的生命周期 | `act` 执行器 | `act` 执行器：启动与 `SIGKILL` | 无 |
| 子调用的序号与内容 | `act` 执行器（一次 `act` 内的进行中状态） | `act` 执行器 | 协调层（提交）、CXP 网关（分发） |
| 子调用记录 | 会话库中 `act` 槽位内的记录 | `SessionStore`：阶段只前进，与终态一致 | 协调层（提交）、模型投影、视图、TUI |
| 零重放、围栏与回执 | CXP 节点的调用记录账本 | CXP 节点 | CXP 网关（对账） |
| `act` 的 effect | 不存储，由子调用记录派生 | 模型投影 | 模型、TUI |
| 槽位结局 | 会话库 | `SessionStore` 的完成事务与阶段结论 | 协调层、模型投影、视图 |
| 技能索引 | CXP 节点 | CXP 节点：发现与 frontmatter 校验 | `lattice-act`（渲染）、模型 |
| CXP 节点进程 | 用户的 systemd 用户服务 | 用户 | CXP 网关 |

## 否决的方案

| 方案 | 否决理由 |
| --- | --- |
| 以 MCP 为线协议与主体，把零重放、回执与结局做成 MCP 扩展 | 不声明扩展的服务器拿不到这些保证，MCP 的每次修订都会波及核心；维护者否决（“为什么要用 mcp 作为主体”） |
| 兼容 MCP，或由 lancet 的适配节点接入 MCP 服务器 | 维护者决定不兼容、不适配（2026-12-06）。服务器对 CXP 是黑箱：effect 只能按整次调用记录，取消后结局不确定，凭据留在第三方进程里，每次 `act` 还要启动服务器进程 |
| 协议留在 lancet 仓库，LATTICE 依赖它 | LATTICE 是唯一的客户端，执行器、结局与会话库都依据协议；协议由使用方持有，节点实现跟随 |
| `act` 留在 CXP 节点内（lancet v1） | 一个脚本只能编排一个节点；LATTICE 拿不到逐次的子调用与 effect |
| `act` 在后台进程内运行（#309 的前提） | `starlark` 进入后台的依赖闭包；解释器失控会拖垮后台，取消无法强制打断，内存没有硬上限 |
| 解释器仍用 WASM 组件 | 与进程边界重复；`wasmtime` 回到 LATTICE（ADR 0009 第 1 节已移除）；原生进程启动更快 |
| agent profile 选择 CXP 节点 | 节点由用户运行，与 agent 无关；换 agent 会改变 CXP 挂载 |
| 按工作区路径映射选择节点（`nodes.toml` 的 `[[workspace]]`） | 会话的路径绑定将由 ADR 0017 去掉，映射随之重写；目录授权在节点配置与映射表中各声明一次；路径写法不规范时静默匹配不上 |
| 按节点报告的目录反推会话用哪些节点 | 开轮要先连接并 `describe` 全部节点才知道谁覆盖会话根，不相干的节点不可用也会拖垮整轮（不静默去掉的规则）；目录不在项目里的节点永远匹配不上 |
| 所有会话挂载全部节点 | 节点授予写与执行，应按会话需要给；每个 CXP 挂载的方法与技能索引进每个请求的 `act` 说明，每轮付 token；任一 CXP 挂载不可用整轮拒绝，一个节点停了会让所有会话提交失败 |
| 在 `nodes.toml` 中列节点与套接字（`[nodes.<名字>] socket`） | 套接字路径在节点配置与 `nodes.toml` 中各写一遍，两处必须一致；约定目录下的文件名就是节点名，只定义一次 |
| 会话库保存协议原文 | 每次协议变化都要登记原文到原文的转换并永久保留夹具，或让读取方解析每个历史版本 |
| 多版本协商 | 两侧由同一用户部署、一起升级；协商与兼容代码只服务于不会出现的组合 |
| 只为 `act` 例外地写 Deadline 终态 | 两套结局规则 |
| 每个子调用在会话库中另设“步” | 新概念，与 Step 冲突 |
| 子调用作为带 InvocationId 的子槽位 | 槽位与 invocation 一一对应；子调用在回复中没有 ToolCall 片段，模型看不到它 |
| 子调用只作为终态中的回执，进度另走临时推送 | 同一事实两条路径；崩溃后临时内容消失；参数与结果画不出来 |
| `lattice-act` 忽略 SIGTERM，unit 保持默认的 `control-group` | 后台崩溃后，systemd 向整个 cgroup 发 SIGTERM，等满 `TimeoutStopSec`（排空上限加 30 秒）才发 SIGKILL；仍在求值的 `lattice-act` 会把重启推迟这么久 |
| `lattice-act` 的内存用 `RLIMIT_AS`、`lattice.service` 的 `MemoryMax=` 或每次 `act` 一个 cgroup 叶组限制 | `RLIMIT_AS` 限的是地址空间；`MemoryMax=` 是后台与全部 `act` 共用的上限，限不住单个 `act`；叶组要复制 lancet 约 520 行 cgroup 代码，只为管住一个单进程的子进程 |
| 用 FUSE 给出统一的文件视图，处理跨节点的别名 | 非特权的 `FUSE_PASSTHROUGH` 不可用（lancet ADR 0002 实测）；LATTICE 会进入文件 I/O 路径；别名问题依旧 |
| 要求各 CXP 节点的句柄名全局唯一，冲突时报错或自动加前缀 | 节点名下的命名空间更简单；别名问题仍要按真实路径核对 |
| 句柄也可作普通参数，在 `arguments` 中按句柄名编码 | lancet 的[首批 API 工具](https://github.com/Skyline10124/lancet/blob/bf35a9e/docs/architecture/lancet-node/tools.md#首批-api-工具)都只作用于一个句柄，`proc.run` 以目录名字符串指定 `cwd`；为它要另定编码，静态检查还要拦跨节点传句柄，只服务没有使用方的形状 |
| 节点另报 `display_name` 或自报名字 | 同一节点有两个给人看的名字；名字只出现在套接字的文件名里，同一目录中文件名唯一 |
| 读取项目内的节点定义或选择 | 项目目录不可信；选用节点即授予执行能力 |
| 保留 `NoTools` | 没有 CXP 挂载时 `act` 执行器给出同样的空目录 |
| CXP 执行器整个放在 `lattice-server` | 后台协调服务里多出 CXP 客户端与连接管理；模型侧的同类工作由 `lattice-llm` 承担 |
| CXP 网关启动 `lattice-act`，由网关实现 `ToolExecutor` | `act` 是 LATTICE 给模型的工具，与节点无关；网关会因此知道槽位记录与 `lattice-act` |
| 现在合并两个仓库 | 维护者决定暂不合并 |

## 影响

### 代码

| 位置 | 变化 |
| --- | --- |
| `lattice-cxp`、`lattice-act`、`lattice-cxp-gateway`（新） | 见第 12 节 |
| `lattice-server` | `act` 执行器；删除 `NoTools`；`open_turn` 改接节点名；`TurnTools::execute` 增加子调用记录接口；协调层提交子调用记录，并为全部结局写终态；`configure` 解析与校验 `node_names` |
| `lattice-conversation` | 结果载荷增加 Cancelled 与 Deadline，`IndeterminateCause` 删除 `Cancelled`；子调用记录的值类型 |
| `lattice-session` | 槽位保存子调用记录并检查其与终态的一致性、会话设置保存 `node_names`、`stops_batch` 与停止原因的推导、格式升版与转换 |
| `lattice-profile`、`lattice-store` | 全局 agents 目录的属主与权限检查从 `lattice-profile` 移入 `lattice-store`，与 CXP 网关读取 `nodes.toml` 共用一份实现 |
| `lattice-context`、`lattice-llm` | 有子调用记录的槽位投影为 `{content, effects}`；新增两条固定文案；上下文大小计入 effects |
| `lattice-ipc` | Step 条目中槽位的形状变化，`configure` 请求与会话设置视图增加 `node_names`，协议版本递增 |
| `lattice-tui` | 子调用行与新结局的显示 |
| `lattice-im` | `im/config.toml` 的 `[telegram]` 增加可选键 `nodes`：`configure(New)` 以它为准，未写时取 `nodes.toml` 的 `default` |
| `lattice-cli` | `lattice tui` 与 `lattice run` 增加 `--nodes`；`daemon install` 写入的 unit 增加 `KillMode=mixed`；`install.sh` 升级时会重新执行 `lattice daemon install`，已安装的 unit 随之更新 |
| `xtask` | 第 12 节的门禁 |
| `install.sh` 与发布包 | 增加 `lattice-act`，与 `lattice`、`lattice-daemon` 装在同一目录 |
| 测试 | 假执行器的 `Cancelled` 与 `Deadline` 改为写终态，相关场景的断言随之修改；新增测试专用的假 CXP v2 节点 |
| lancet | 见 lancet ADR 0004 |

### 数据与接口

- 新的可选配置文件 `~/.lattice/nodes.toml`（只有 `default`），新的约定目录 `~/.lattice/nodes/`（CXP 节点在其中监听套接字）。
- 会话库格式版本递增一次（槽位与会话设置），并登记转换（第 11 节）。
- IPC：Step 条目中的槽位增加两种结局与子调用记录，`configure` 请求与会话设置视图增加 `node_names`，协议版本递增。
- 冻结目录中 `act` 的 `tool_identity` 记下每个 CXP 挂载的 `node_id` 与 `catalog_digest`。

### 行为

- `node_names` 非空的会话，模型请求带 `act`；其余会话与今天相同。
- CXP 节点不可用、版本不符、路径重叠、技能索引超限，或开轮准备超过 10 秒时，提交在接受前被拒，诊断写明节点名与原因。
- 被取消或超时的 `act` 写入 Cancelled 或 Deadline 终态，模型与 TUI 都能看到已发生的 effect；effect 不完整的子调用标明原因。
- 到达 deadline 后，等待在途子调用结算至多再用 `settle_grace_ms`，随后的必要写入另计。
- 停机排空期间 `act` 照常运行：`lattice.service` 的 SIGTERM 只发给后台主进程。
- IM 发起的轮次按 `im/config.toml` 的 `nodes`（未写时取 `nodes.toml` 的 `default`）使用 CXP 节点。
- 会话中途用 `configure(Existing)` 改 `node_names`，从下一轮起生效；历史中已有的 `act` 调用不变。名单改空而历史中仍有 `act` 调用时，请求不带工具定义，provider 是否接受由 provider 决定；恢复办法是改回名单，或 `rewind` 到没有 `act` 调用的位置。

### 合同（随实施修订）

- 新增 CXP 合同目录 `docs/architecture/cxp/`：协议（由 lancet 的协议合同迁入并改为 v2）、`act` 执行器与 `lattice-act`、CXP 网关（节点名与套接字、默认名单、开轮与对账）。
- [Step 执行与结果保存](../architecture/session/steps.md)：结局表、子调用记录与停止原因。
- [Turn 的接受与模型步骤](../architecture/session/acceptance.md)：配置目录增加 `nodes.toml` 与 `nodes/`，工具目录的来源与开轮准备的期限，配置拒绝的原因。
- [会话设置](../architecture/session/settings.md)与[实现模块与公开操作](../architecture/session/operations.md)：`node_names` 字段，`configure` 的请求字段与取值规则。
- [重开、取消与未完成状态](../architecture/session/recovery.md)：取消与 deadline 写入终态，崩溃后子调用的读出；[停止后台](../architecture/session/recovery.md#停止后台)的排空期间 `act` 照常运行，`lattice.service` 的 `KillMode=mixed`。
- [对话数据与模型投影](../architecture/session/conversation.md)：有子调用记录的槽位的投影。
- [会话与 Turn](../architecture/session/README.md)、[私有存储与持久化](../architecture/storage.md)：槽位与格式版本。
- [Crate 职责与依赖边界](../architecture/crates.md)：三个新 crate 与门禁；`lattice-server` 的职责增加 `act` 执行器。
- [对话记录与工具显示](../architecture/tui/transcript.md)：子调用行与新结局。
- [IM 网关](../architecture/im.md)：IM 发起的轮次的工具与 `nodes` 配置键。
- [测试工程](../development/testing.md#假工具与故障注入)：system harness 以测试专用的假 CXP 节点代替真实节点。
- [领域术语](../reference/glossary.md)：新增 CXP、CXP 节点、CXP 网关、CXP 挂载、操作、子调用、`act` 与 `act` 执行器；修订 Tool、ToolExecutor、ToolOutcome 与调用槽位；删除 NoTools。

### 与其他 ADR 的关系

| ADR | 关系 |
| --- | --- |
| [ADR 0006 第 7 节](0006-tree-session-and-global-redb-store.md#7-调用槽位) | 修订：Cancelled 重新成为槽位结局，表示调用已结算；“分发后的取消属于效果未知”只适用于没有结算的调用 |
| [ADR 0008 第 3、5 节](0008-backend-api-commands-view-queries.md#3-视图按会话推送现在是什么) | 沿用：子调用的进展随 Step 整条重推 |
| [ADR 0008 第 11 节](0008-backend-api-commands-view-queries.md#11-协议版本) | 沿用：IPC 协议版本递增 |
| [ADR 0009 第 1 节](0009-remove-legacy-lancet-tool-executor.md#1-删除旧-lancet-与相关入口) | 沿用：LATTICE 进程不加载 WASM、不读写工作区文件；`lattice-act` 原生运行 Starlark，不做文件 I/O |
| [ADR 0009 第 2 节](0009-remove-legacy-lancet-tool-executor.md#2-工具执行收窄为-toolexecutor) | 修订：`Cancelled` 与 `Deadline` 写入终态；执行器把子调用的分发与结算交给协调层提交；生产执行器由 `NoTools` 改为 `lattice-server` 中的 `act` 执行器，它经 CXP 网关访问节点；`open_turn` 的工作区参数改为节点名 |
| [ADR 0009 第 7 节](0009-remove-legacy-lancet-tool-executor.md#7-新-lancet-的接回边界) | 落实：本 ADR 即接回 ADR，四件事见第 11 节 |
| [ADR 0010 第 4 节](0010-protocol-adapters-and-configured-providers.md#4-全局配置与凭据) | 扩展：配置目录增加 `nodes.toml` 与 `nodes/`；项目目录不提供 CXP 节点 |
| [ADR 0011 第 3 节](0011-im-gateway-inside-backend.md#3-后台由-systemd-user-service-托管) | 修订：unit 增加 `KillMode=mixed`，停机时 SIGTERM 只发给后台主进程；后台退出后，systemd 以 SIGKILL 回收残留的 `lattice-act` |
| [ADR 0011 第 14 节](0011-im-gateway-inside-backend.md#14-工具) | 落实：IM 发起的轮次按 `im/config.toml` 的 `nodes` 使用 CXP 节点，不按发送者区分 |
| [ADR 0012](0012-backend-owns-session-settings.md) | 扩展：会话设置增加 `node_names`，`configure` 请求增加 `node_names`；会话的项目绑定不变，ADR 0017 去掉它 |
| [ADR 0014](0014-model-context-domain.md) | 扩展：工具结果的投影增加 `effects`；ContextOp 不能改写它 |
| [ADR 0015 第 2 节](0015-retain-sessions-across-store-format-upgrades.md#2-每次升版登记一份转换) | 沿用：升版时登记转换 |
| lancet ADR 0001、0002 | 部分由 lancet ADR 0004 取代：协议移入本仓库，`act` 移到 LATTICE |
