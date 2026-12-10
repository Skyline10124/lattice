---
status: proposed
---

# ADR 0017：会话不绑定工作区，agent profile 只读全局目录

## 背景

### 现状

以下按 lattice `main` 的 `70b552a2` 核对。

| 方面 | 现状 | 出处 |
| --- | --- | --- |
| 会话的项目绑定 | Session 记录保存规范项目路径的原始字节，`configure(New)` 时写入，之后不变；项目移动到别的路径后需要新建会话 | [项目绑定](../architecture/storage.md#项目绑定) |
| 请求中的工作区 | `configure`、`submit`、`feed`、`context_op`、`trigger` 与 `rewind` 都带 `workspace`；后台规范化后与绑定逐字节比较，不符返回 Conflict（`binding_mismatch`），会话库写入时再核对一次 | [写操作的错误优先级](../architecture/session/operations.md#写操作的错误优先级)、[请求身份与找回](../architecture/session/recovery.md#请求身份与找回) |
| 前端 | `lattice tui S` 先比对会话的项目路径与当前目录，不符则退出；`lattice session list` 与 `log` 显示项目路径 | [TUI](../architecture/tui/README.md)、[公开操作](../architecture/session/operations.md#实现模块与公开操作) |
| agent profile 的查找 | `configure` 给出 `agent` 时按 `workspace` 查找：`<workspace>/.lattice/agents/<agent>/agent.toml` 优先，其次全局 `agents/<agent>/agent.toml`。全局目录检查属主与权限，项目内的 profile 不检查 | [configure 的计算基准与保存](../architecture/session/settings.md#configure-的计算基准与保存)、[配置来源与后台启动](../architecture/session/acceptance.md#配置来源与后台启动) |
| IM | `im/config.toml` 的 `[telegram]` 有 `workspace`（绝对路径，规范化后必须是真实目录），`configure(New)` 用它 | [IM 网关](../architecture/im.md) |
| 工具目录 | `ToolExecutor::open_turn` 的参数是工作区；生产执行器 `NoTools` 不使用它 | [ADR 0009 第 2 节](0009-remove-legacy-lancet-tool-executor.md#2-工具执行收窄为-toolexecutor) |
| 会话库升版 | 每次升版登记一份转换，旧会话保留 | [ADR 0015 第 2 节](0015-retain-sessions-across-store-format-upgrades.md#2-每次升版登记一份转换) |

### 问题

1. 绑定检查没有对应的使用方：会话不拥有工作区内容，生产的工具执行器不使用工作区，LATTICE 不读写其中的业务文件。检查的唯一效果是会话只能在创建它的目录里续写，项目换了路径，旧会话就不能再用。
2. 工作区在后台唯一有实际作用的地方是 profile 查找，而项目目录随仓库检出、内容不可信：项目内的 profile 能设置系统提示与模型，且不做属主与权限检查。
3. ADR 0016 让会话在设置中保存要用的节点名，工具与路径无关。工作区在会话与工具两侧都不再承担职责，却要经过六类请求、会话库、TUI 与 IM 配置，并带着路径规范化失败等专门的拒绝。

### 维护者已确定的事项

- 2026-11-12：“现在没有工作区这个概念了”，以后是工作节点（“以后就只有工作节点了 worknode_id”）；去掉项目路径的 ADR 等新 LANCET 写完再起草（“现在还起草不了，lancet 还没写呢，没有条件”）。
- 2026-12-10：会话从现在开始不绑定工作区（“节点是节点，会话是会话”）；去掉绑定另立 ADR（“另立 ADR”）；项目内的 profile 不再读取，agent profile 只读全局目录（“只读全局 profile”）。

新 LANCET 的 ADR（lattice ADR 0016、lancet ADR 0004）已于 2026-12-10 批准，2026-11-12 的前提成立。

### 约束

| 约束 | 出处 |
| --- | --- |
| 会话库升级格式时保留旧会话 | [ADR 0015](0015-retain-sessions-across-store-format-upgrades.md) |
| 每个概念一个状态持有者，不为已有概念新增第二条路径 | [工程规范](../development/engineering.md#归属) |

## 决策

### 1. 会话不绑定工作区

- Session 记录不含项目路径。`configure`、`submit`、`feed`、`context_op`、`trigger` 与 `rewind` 的请求不带工作区；Conflict 的原因由五种变为四种：`turn_id_used`、`session_exists`、`settings_changed`、`position_changed`。
- 任何目录里的客户端都可以打开、续写与退回任何会话：`lattice tui S` 与 `lattice session` 子命令不比对路径，`session list` 与 `log` 不显示路径。
- 前端不读取当前目录，后台不规范化工作区路径；写操作的错误优先级里没有“工作区路径不规范”与“项目绑定不符”两步。
- 会话触达的外部上下文只由会话设置选定（`node_names`，ADR 0016 第 2 节）。

### 2. agent profile 只读全局目录

- `configure` 给出 `agent` 时读取 `<配置目录>/agents/<agent>/agent.toml`，配置目录是后台环境中的 `$HOME/.lattice`。项目目录里的 `.lattice/agents` 不读取。
- 全局 agents 目录的属主与权限规则（[配置来源与后台启动](../architecture/session/acceptance.md#配置来源与后台启动)）适用于全部 profile。
- profile 找不到时，配置错误写出全局路径。

### 3. 会话的工作空间是节点视图

- 会话能触达什么，由会话设置的 `node_names` 选定，各节点报告自己的目录句柄、操作与技能（ADR 0016 第 3、4 节）。这份节点视图是派生的，来源只有三处，各有唯一的持有者：

| 内容 | 来源 |
| --- | --- |
| 选用了哪些节点 | 会话设置的 `node_names` |
| 每个节点有哪些目录句柄、操作与技能 | 上一轮冻结在会话库配置表中的目录，以及节点现在报告的 `describe` |
| 会话改动过哪些目标 | 会话树当前路径上子调用记录的 effect，随 `rewind` 移动的当前位置变化 |

- 视图只读，LATTICE 不为它另存状态：节点才是目录与文件的权威，用户在终端里的改动、共用同一节点的其他会话和 `proc.run` 的写入都不经过会话库。
- 视图把两类目录并列给出：冻结的目录一定读得到；节点现在报告的目录在节点不可用时读不到，如实报告。effect 的汇总是近似的，因为 effect 可能不完整（ADR 0016 第 7 节）。
- 视图的界面与查询接口随 ADR 0016 第 14 节的 `/nodes` 面板设计。

### 4. 会话库升版，转换删除项目路径

- Session 记录删除项目路径，会话库格式版本递增一次，按 [ADR 0015](0015-retain-sessions-across-store-format-upgrades.md#2-每次升版登记一份转换) 登记转换：转换只删除这一个字段，旧会话照常使用。
- 版本号在实施时按当时的最新版本递增；ADR 0016 的升版另行登记。

### 5. IM 配置

`im/config.toml` 的 `[telegram]` 删除 `workspace`，保留 `allowed_senders` 与 `agent`（ADR 0016 增加可选的 `nodes`）。仍含 `workspace` 的配置按未知配置项拒绝，诊断列出支持的键，删除该键后恢复。

### 6. 实施顺序

| 阶段 | 内容 | 验证 |
| --- | --- | --- |
| 1 | profile 只读全局：`lattice-profile` 与 `configure` 的查找，settings.md 与 acceptance.md 的相应合同 | `lattice-profile` 与 `lattice-server` 的测试；属主与权限检查覆盖全部 profile |
| 2 | 去掉绑定：会话库升版与转换，IPC 的六类请求与会话记录，后台，TUI、CLI 与 IM；一次改完，不留兼容层 | wire 快照随字段删除重新生成；转换按 [ADR 0015 第 6 节](0015-retain-sessions-across-store-format-upgrades.md#6-门禁)的门禁核对；system harness 覆盖换目录续写同一会话 |

### 7. 范围之外

- 节点视图的界面与查询：随 ADR 0016 第 14 节的 `/nodes` 面板设计。
- 会话列表如何帮助用户认出会话：沿用现状的其余列，只去掉项目路径。

## 归属

| 概念 | 状态持有者 | 规则执行者 | 只使用结果的组件 |
| --- | --- | --- | --- |
| 会话选用的节点 | 会话设置的 `node_names` | `configure`（ADR 0016 第 2 节） | `act` 执行器、节点视图 |
| agent profile 的来源 | 用户维护的全局 `agents/` | `lattice-profile`：查找、属主与权限检查 | `configure` |
| 节点视图 | 无，由第 3 节的三处来源派生 | 视图的只读查询（后续设计） | TUI、CLI |

## 否决的方案

| 方案 | 否决理由 |
| --- | --- |
| 保留项目路径，只作显示或分组 | 没有使用方；路径随项目移动而失真；留着就是第二处“会话属于哪里”的状态 |
| `configure` 带临时目录，只用于查找项目内 profile | 路径概念留在 IPC，后台仍要规范化；项目内的 profile 来自随仓库检出的目录，可以设置系统提示与模型 |
| 项目内 profile 保留，按全局目录的规则检查属主与权限 | 属主与权限防的是其他用户改写；仓库由当前用户检出，检查必然通过，防不住仓库本身的内容 |
| 在宿主上拼出物理的工作空间目录（符号链接树、bind mount、FUSE） | `lattice-act` 的 seccomp 禁止文件 I/O；各节点沙箱互不可见，跨节点的路径只会误导模型；绕过句柄方法的读写不进子调用记录，丢失逐次 effect。ADR 0016 已否决 FUSE 视图 |
| 在会话库保存工作空间状态（触及的目标集合、目录快照） | 节点才是权威，保存的副本会与它失步，还要随 `rewind` 切分支 |
| 过渡期保留 `workspace` 字段，后台忽略 | 同一概念并存新旧两条路径；`lattice` 与 `lattice-daemon` 同一构建发布，协议版本递增即可 |

## 影响

### 代码

| 位置 | 变化 |
| --- | --- |
| `lattice-session` | 删除 `ProjectPath` 与 Session 记录的项目路径；创建、更新设置与 `rewind` 不再接收路径，没有 `BindingMismatch`；列表与会话头不含路径；格式升版与转换 |
| `lattice-ipc` | 六类请求删除 `workspace`；Conflict 原因删去 `binding_mismatch`；会话记录删除项目路径；协议版本递增，wire 快照重新生成 |
| `lattice-server` | 删除工作区解析（`LocalWorkspaceRoot`）与全部绑定核对；`configure` 只向 profile 查找传全局目录；错误优先级删去两步 |
| `lattice-profile` | 发现路径只有全局 agents 目录；删除项目内查找与“是否全局”的分支，全部 profile 做属主与权限检查 |
| `lattice-local` | `LocalClient` 的请求不再带工作区 |
| `lattice-tui` | 删除打开会话时的路径比对与路径参数 |
| `lattice-cli` | `tui`、`run` 与 `session` 子命令不再读取当前目录；`session list` 与 `log` 去掉项目路径 |
| `lattice-im` | 配置删除 `workspace`；`configure(New)` 不带路径 |
| `lattice-system-harness` | 夹具与场景去掉工作区参数 |

### 数据与接口

- 会话库格式版本递增一次，登记转换（第 4 节）。
- IPC 协议版本递增；六类请求、会话记录与 Conflict 原因的形状变化。
- CLI `--json`：`session list` 与 `log` 的会话记录不含项目路径。
- `im/config.toml`：删除 `workspace`。
- 项目内的 `.lattice/agents/<名字>` 不再读取：要继续使用的 profile 移到 `~/.lattice/agents/<名字>`。

### 行为

- 任何目录里的客户端都可以续写任何会话；项目移动或换机器后，旧会话照常使用。
- 项目目录不能再改变模型、系统提示或档位；全部 profile 受属主与权限检查。
- `configure` 找不到 profile 时，诊断只写全局路径。
- 已有的 `[telegram] workspace` 使 IM 配置无效，直到删除该键。

### 合同（随实施修订）

- [存储](../architecture/storage.md)：删除“项目绑定”一节与对 Local Workspace 的提及，改写“后台可同时服务多个项目和 Session”一句。
- [会话与 Turn](../architecture/session/README.md)：Session 的定义与 Session 记录一行去掉项目绑定。
- [并发与一致性](../architecture/session/concurrency.md)：“会话库与项目绑定”一节改为“会话库”，去掉绑定要求。
- [公开操作](../architecture/session/operations.md)：各操作的参数、`list` 与 `log` 的内容、写操作的错误优先级。
- [请求身份与找回](../architecture/session/recovery.md)：Conflict 原因表。
- [会话设置](../architecture/session/settings.md)：`configure` 的计算基准与保存。
- [Turn 的接受与模型步骤](../architecture/session/acceptance.md)：配置来源表的 agents 目录行，全局 agents 目录的权限一条。
- [一轮的流程](../architecture/session/flow.md)：提交步骤中的规范工作区与项目绑定。
- [TUI](../architecture/tui/README.md)：启动方式表。
- [IM 网关](../architecture/im.md)：配置文件一行与配置核验。
- [crate 清单](../architecture/crates.md)：`lattice-server` 的职责。
- [领域术语](../reference/glossary.md)：删除 Local Workspace；修订 Session、ToolExecutor 与会话树词条中的相关用语。

### 与其他 ADR 的关系

| ADR | 关系 |
| --- | --- |
| [ADR 0012 第 2、7、8 节](0012-backend-owns-session-settings.md) | 取代：`configure` 的 `workspace` 参数与项目绑定核对（第 2 节）、TUI 的路径比对（第 7 节）、会话的项目绑定（第 8 节）；其余沿用，路径的无损表示仍用于升级命令的备份路径等字段 |
| [ADR 0010 第 4 节](0010-protocol-adapters-and-configured-providers.md#4-全局配置与凭据) | 修订：agents 目录只有配置目录下的 `agents`，项目内的 `.lattice/agents` 不再读取 |
| [ADR 0011 第 7、9 节](0011-im-gateway-inside-backend.md#7-im-网关) | 修订：`[telegram]` 删除 `workspace`，`configure(New)` 不带路径 |
| [ADR 0015](0015-retain-sessions-across-store-format-upgrades.md) | 沿用：升版登记转换，旧会话保留 |
| ADR 0016 | 配合：节点由会话设置选定，不依赖工作区（第 2 节）；`open_turn` 的参数由工作区改为节点名（第 3 节） |
