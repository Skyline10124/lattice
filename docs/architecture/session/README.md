---
status: active
---

# 会话与 Turn

> 类型：架构合同
> 上位依据：[项目宪章](../../governance/charter.md)、[宿主平台](../platform.md)
> 决策记录：[ADR 0006](../../adr/0006-tree-session-and-global-redb-store.md)、[ADR 0007](../../adr/0007-session-tree-as-single-authority.md)、[ADR 0008](../../adr/0008-backend-api-commands-view-queries.md)、[ADR 0010](../../adr/0010-protocol-adapters-and-configured-providers.md)、[ADR 0012](../../adr/0012-backend-owns-session-settings.md)、[ADR 0013](../../adr/0013-user-image-input.md)、[ADR 0014](../../adr/0014-model-context-domain.md)

## 目的与范围

用户向一个会话提交任务，后台接受后驱动模型、执行模型选择的 Tool、保存调用结果，再把结果交给模型继续回答。用户可以同时观察进度，也可以关闭终端，稍后重新连接查询状态和读取已保存的对话；需要从较早的位置换一种说法继续时，把会话退回树上的某个节点再发送。

本合同说明会话如何创建与持有设置，一次任务如何被接受、执行和保存，会话历史如何组织成树，以及用户中途离开、取消任务或后台重启后如何继续处理。模型请求怎样发出、发到哪里、带什么凭据，由[模型接入合同](../llm/README.md)维护。

以下以未选用 CXP 节点的纯对话流程为贯穿场景：用户提出问题，后台为这一轮冻结空的工具目录，不向模型暴露工具，模型直接给出完整回答并关闭这一轮。选用 CXP 节点后，模型可调用 `act`，同一轮可经历登记、执行与续跑的多步工具循环，见[调用槽位](steps.md#调用槽位)。

## 模型与职责

### 会话、Turn 与会话树

- **Session（会话）** 保存用户的一段持续对话，以 `SessionId` 标识，永久绑定用户工作的项目（`ProjectPath`）。客户端生成 `SessionId`，经 `configure(New)` 显式创建为[草稿会话](concurrency.md#会话状态与草稿清理)。Session 记录保存身份、项目绑定、当前位置与时间；下一轮将使用的配置另存为[会话设置](settings.md)。
- **Turn** 是后台接受的一次用户任务：纯对话场景包含用户问题与模型的完整回答；工具循环中，中间的工具调用步骤与最终回答也属于同一 Turn。客户端在提交前生成 `TurnId`（UUID v4）；接受结果不明时，按 TurnId 查询找回这一次请求。

会话历史是一棵树，树上的节点是会话中发生过什么的唯一权威：后台为会话提交的每一件事都写在节点上，其他记录是节点的一部分、指针，或从节点得出的索引。节点有四种：

| 节点 | 内容 |
| --- | --- |
| 根 | 序号 `0`，没有内容，代表空对话；每个 Session 只有这一个根，建立 Session 时写入 |
| `Input` | 一条用户输入事件：来源渠道（`Channel`）、接受时间、接受时冻结的可选时区与来源，以及规范化后的有序文本/图片片段，见[用户图片与单轮输入规范化](conversation.md#用户图片与单轮输入规范化)与[上下文时间与时区](conversation.md#上下文时间与时区)；不属于任何 Turn |
| `ContextOp` | 一条只追加的上下文编辑：操作渠道、接受时间与非空编辑列表；归约模型上下文时按路径顺序作用于祖先节点，不修改历史节点 |
| `Step` | 一轮中的一个模型步骤：所属 TurnId、步骤序号、各次模型请求（尝试）、完整回复、每个工具调用一个槽位、结束方式与最后一次推进的时间，见[Step 节点与事务序列](steps.md#step-节点与事务序列)。每轮第 0 步另带不可变的 `turn_start`：接受时间、agent 名、模型、provider、推理档位、执行限制、配置摘要、触发渠道，以及同一接受事务写入的输入节点 |

- **NodeId** 是每个 Session 内单调递增的 `u64`，写入节点时分配，根之后的首个节点为 `1`，父节点序号恒小于子节点。跨 Session 引用写作 `(SessionId, seq)`，用户可以直接输入序号。
- **当前位置**是 Session 记录中的一个 NodeId：新节点以当前位置为父，写入后当前位置前移到新节点。
- **父子关系只表示先后。** 节点属于哪个 Turn、是第几步，由 `Step` 节点上的 TurnId 与步骤序号表达。一个 Turn 从 `Step 0` 开始，后续 `Step` 序号连续；`submit` 在同一事务中先追加本轮的 `Input` 节点，再预留 `Step 0`。树上的分叉只由 `rewind` 产生，表示同一位置之后的另一种后续。

消息内容由有序片段组成：文字、图片引用（仅用于用户消息）、模型推理内容（reasoning）、工具调用请求（ToolCall）或调用结果（ToolResult）。一次工具调用以 `InvocationId` 标识，一个 Step 可以包含多次调用，一个 Turn 可以包含多个 Step。

#### 预留、progress 与结论

Step 节点在这一步开始之前预留。接受一轮的事务预留携带 `turn_start` 的第 0 步；一个 Step 决定继续请求模型时，关闭它的事务同时预留下一步。预留的 Step 没有尝试，也没有回复。Turn 以完成或停止结束时不预留下一步。

Step、尝试和调用槽位都会经历几个阶段。节点为它们各保存一项 `progress`，即最后到达的阶段：它到达时写入，只前进，此后不因关闭、取消或进程退出而改动。最后一个阶段带着实际结果；停在其他阶段时，结论由阶段本身确定，不另设字段：

| 对象 | `progress` | 停在这里时的结论 |
| --- | --- | --- |
| Step | `Reserved`、`Requesting` | 停止，原因为进程退出 |
| Step | `Executing` | 停止，原因由各槽位的结果推出，推不出时为进程退出 |
| Step | `Closed { end }` | `end`：继续、完成，或停止及实际原因 |
| 尝试 | `Sent` | 停止，原因为进程退出 |
| 尝试 | `Ended { end, diagnostic }` | `end`：完成，或停止及实际原因、部分正文 |
| 调用槽位 | `Registered` | NotExecuted |
| 调用槽位 | `Started` | Indeterminate，没有取得结果 |
| 调用槽位 | `Terminal { result }` | `result`：工具执行器给出的结局与载荷 |

调用槽位还可以按序号关联[子调用记录](steps.md#子调用记录)，每条记录的阶段只从 `Dispatched` 前进到 `Settled`。

这张表是结论的唯一来源，所有读者经会话库的同一处取得。所以树上没有空缺：任何时刻，每个调用槽位都有结果，每次尝试和每个 Step 都有结束方式。执行者在任何时刻消失，树上已有的内容就是这一轮的结局，不需要事后补写。各阶段的事务和推导规则见 [Step 执行与结果保存](steps.md)。

树只追加节点。已使用会话中只有一个节点可以改写：Session 中序号最大、尚未到达 `Closed` 的 Step，由执行这一轮的协调层在 `progress` 前进时改写。`Input`、`ContextOp`、已关闭的 Step、之后已写入新节点的 Step，以及 `turn_start`，都保持不变。

未到达 `Closed` 的 Step 可能仍在执行，也可能执行者已经消失、它就停在那一步。两者在树上没有区别，区别在于后台是否仍持有这一轮的 Owner，见[执行者消失后的 Turn](recovery.md#执行者消失后的-turn)。不是 Session 最后接受的那一轮，一定不在执行。

Turn 没有单独保存的结局，也没有单独的结束节点：最后一个 Step 以完成或停止到达 `Closed` 时这一轮关闭，结局由它的结论决定，见[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)。

#### 表、读取范围与 rewind

会话库中的记录：

| 记录 | 键 | 内容 | 写入与修改 |
| --- | --- | --- | --- |
| 节点 | `(SessionId, seq)` | 根、`Input`、`ContextOp` 与 `Step` | 追加；已使用会话中只有末端未关闭的 Step 可改写，草稿会话逾期后可整体删除 |
| 配置 | 内容摘要 | 一轮所用的系统提示与工具目录，由 `turn_start` 的配置摘要引用；内容相同的只存一份 | 接受时尚无同一摘要才写入，之后不变 |
| TurnId 索引 | `TurnId` | 这一轮 `Step 0` 的位置，用于按 TurnId 找回、取消和查看详情 | 与 `Step 0` 同事务写入 |
| Session 记录 | `SessionId` | 身份、项目绑定、创建与更新时间、当前位置 | `configure(New)` 时写入；当前位置随节点写入和 `rewind` 移动，更新时间随 `configure` 与写入事务刷新 |
| 会话设置 | `SessionId` | 有效 profile、内联系统提示、可选的模型与推理档位，以及选用的 CXP 节点名单，见[会话设置](settings.md) | `configure` 写入；接受事务与 `rewind` 不修改 |
| InvocationId 索引 | `InvocationId` | 调用所在的 Step 与片段位置 | 登记调用时写入 |
| 子调用（`subcalls`） | `(InvocationId, ordinal)` | 所属槽位的一条[子调用记录](steps.md#子调用记录) | 分发时追加，结算时只补全最后一条待结算记录 |
| 图片字节（`blobs`）与元数据（`blob_meta`） | 图片 SHA-256 | 原始图片字节，以及媒体类型与字节长度；由 `Input` 与 `ContextOp` 中的图片引用指向，相同摘要只存一份 | 写入含图节点或接受含图轮次时去重追加；删除草稿与 `rewind` 不回收 |

一轮的结局、notice、用量汇总和结束时间都从它的 Step 节点得出。配置与图片以内容摘要为键，不会与引用它的节点不一致；两个索引是派生记录，与节点同事务更新。视图、对话分页与 `session log` 只读取图片引用，只在编码模型请求时才读取图片字节。

会话库按两条职责独立的路径读取（[ADR 0014](../../adr/0014-model-context-domain.md)）：

- **原始历史**（面向人类与审计）：视图、历史分页、`log`、`usage` 与 `turn` 沿当前位置或指定节点的父链直接读取节点，不经上下文归约。
- **有效模型上下文**（面向模型请求与 `inspect`）：沿根到指定节点的父链收集 `Input`、`ContextOp` 与各 `Step`，交给 `lattice-context` 归约，再投影为发往请求网关的对话，每个存活的 `Input` 以携带渠道、[接受时间与时区](conversation.md#上下文时间与时区)的 `<lattice-context>` 标签包裹。Step 的正文选择见[模型投影](conversation.md#回放与跨-provider-投影)，根不含内容。

要让模型上下文与当前视图换到其他分叉上的对话，先 `rewind` 到那里；历史分页按给定节点的父链读取，不受当前位置限制，见[观察与重连](recovery.md#观察与重连)。

`rewind N` 只有一种语义：把当前位置移到节点 N 本身，下一次提交的新节点以 N 为父。它只移动这个指针，不在树上写入节点。改写某条用户输入就是退回到它的父节点再发送，改写第一条消息就是 `rewind 0`。退回到一个既无完整回复也无部分正文的 Step，与退回到它的父节点，发给模型的上下文相同。

当前 agent 是会话设置中的 agent；每一轮实际使用的 agent 记在它的 `turn_start` 上。`rewind` 不改变会话设置，所以退回旧节点（包括根）后当前 agent 不变；经 `configure` 指定 agent 才会加载该 agent 的 profile 并更新会话设置。

### 组件与接口

后台 API 分为三类：命令改变会话或执行（`configure`、`feed`、`context_op`、`trigger`、`submit`、`cancel`、`rewind`），视图推送会话现在的样子（`watch`），查询读取已写入的事实（`head`、`history`、`inspect`、`turn`、`list`、`log`、`usage`）。一次提交或独立触发经 `LocalTurn` 进行：它是这次提交的客户端句柄，保留原请求身份，处理接受回执、取消意图与退出交接；它不是第二个持久 Turn，也不拥有后台执行。

| 角色 | 负责的工作与交接 |
| --- | --- |
| 前端 CLI / TUI | 接收输入、选择操作，生成会话与请求身份，经 `configure` 创建会话或更新设置；发起提交、退回或取消，观察会话视图并决定何时退出 |
| 客户端库 LocalClient / LocalTurn | 交付配置与原提交请求，处理接受回执、取消意图与退出交接；转交视图与查询 |
| 后台入口 serve | 接收本地连接，维护后台实例及连接资源，把请求交给 Backend |
| 后台任务管理 Backend / Owner | Backend 管理准入、草稿清理、视图与查询，并保存本进程的执行诊断；准入时读取设置与凭据，见[执行配置冻结](acceptance.md#执行配置冻结)。Owner 监督已接管的操作，并为正在执行的 Turn 保留当前尝试的生成中文字；从准备起持有同一取消载体，直到执行核心收尾或给出明确诊断，前端退出不改变这份责任 |
| 执行协调 TurnCoordinator | 推进一次 Turn：请求模型、组织工具调用、把每一步进度写入会话库，最后关闭 Step 与 Turn |
| 模型驱动 ModelStepDriver | 接收对话和本次配置，经请求网关请求模型，把响应交回 TurnCoordinator |
| 工具执行 ToolExecutor | 为每轮给出工具目录，执行已登记的调用，返回执行结局与载荷 |
| 会话库 `lattice-session` | 保存上表全部记录；每次推进是一个事务 |

前端负责用户交互，LocalClient 负责操作交付与连接，后台负责任务生命周期与视图，TurnCoordinator 负责持久执行流程，会话库负责事实的保存与一致性。各 crate 与公开操作见[实现模块与公开操作](operations.md)。

## 文件索引

| 文件 | 内容 |
| --- | --- |
| [settings.md](settings.md) | 会话设置、设置版本、`configure` 的计算基准与档位规则 |
| [flow.md](flow.md) | 从配置与提交到结果可见的完整流程，以及用户读到的几种事实 |
| [operations.md](operations.md) | 调用层级、公开操作、CLI 命令与输出、退出码、凭据私有交换及用量查询 |
| [acceptance.md](acceptance.md) | Turn 的接受、执行配置冻结、配置拒绝、模型请求及执行预算 |
| [conversation.md](conversation.md) | 有序消息、ToolCall、用户图片与跨 provider 回放投影 |
| [steps.md](steps.md) | Step 节点与事务序列、调用槽位，以及关闭 Step 与 Turn |
| [recovery.md](recovery.md) | 请求身份与找回、`configure` 的找回、观察与重连、取消与退出、执行者消失后的 Turn 及停止后台 |
| [concurrency.md](concurrency.md) | 会话库与项目绑定、事务与一致性、操作锁、会话状态与草稿清理、范围边界及输入与传输限制 |

## 承接

记录格式或事务序列修改须检查已存记录、调用方与读取校验。背景取舍见 [ADR 0012](../../adr/0012-backend-owns-session-settings.md)、[ADR 0010](../../adr/0010-protocol-adapters-and-configured-providers.md)、[ADR 0007](../../adr/0007-session-tree-as-single-authority.md)、[ADR 0006](../../adr/0006-tree-session-and-global-redb-store.md) 与 [ADR 0005](../../adr/0005-durable-turn-invocation-and-private-git-stores.md) 中的有效决策；各 crate 的局部规则见[会话](../../../crates/lattice-session/AGENTS.md)、[后台](../../../crates/lattice-server/AGENTS.md)、[对话](../../../crates/lattice-conversation/AGENTS.md)和 [Agent](../../../crates/lattice-agent/AGENTS.md)入口。
