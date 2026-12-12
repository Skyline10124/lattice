---
status: active
---

# Turn 的接受与模型步骤

> 所属领域：[会话与 Turn](README.md)

## 请求接受

接受事务只作用于已有会话，分为带 `1..=N` 条新输入的 `accept_turn`（对应 `submit`）与不写入新输入的 `trigger_turn`（对应独立 `trigger`）。执行核心持有 SessionExecutionLock 后核对请求身份、项目绑定、设置版本、可选位置基线 `expected_position` 与输入，并验证用户消息、工具目录及执行限制；不创建 Session 记录，也不写会话设置。带输入的提交在进入接受事务前经 `TurnInput` 按[保序规范化规则](conversation.md#用户图片与单轮输入规范化)核验与规范化，规范化后为空或违反跨批次文本、图片上限时拒绝接受；独立触发（`trigger`）在落库前检查当前路径归约后的有效模型上下文非空（为空时返回 `BadRequest`）。

在冻结配置与本轮工具目录之后、进入接受事务之前，执行核心在持有 `SessionExecutionLock` 期间以与实际首步相同的构造拼装本轮首步完整请求，经 [`ResolvedRequest::check_request`](../../../crates/lattice-llm/src/gateway.rs) 检查模型图片输入能力与本地请求体预算：当前路径有效历史或本轮输入包含图片而目标模型明确不支持图片时，按配置错误拒绝；编码后的请求体超过 `32 MiB` 本地请求体预算时，返回 `BadRequest` 并给出固定说明（见[发送前检查与大小限制](../llm/protocols.md#发送前检查与大小限制)）。预检未通过时不调用接受事务，不写入会话树与 `blobs` 表。

接受事务写入以下事实：

- 若规范化后的输入包含图片（仅 `accept_turn`），先在同一写事务中按 SHA-256 摘要去重写入 `blobs` 表中尚无的原始图片字节；表中已有同一摘要时跳过写入。
- 按序追加本轮的 `Node::Input` 节点（仅 `accept_turn`，每条含来源渠道、接受时间与规范化后的有序文本/图片引用片段，首个节点的父节点为 Session 当前位置，后续节点依次接在前一输入节点之后；草稿会话的首条 `Input` 为 `1`、父节点为根节点 `0`）。
- 预留第 0 步（`Node::Step`，`step_ordinal = 0`，停在 `Reserved`），父节点为本轮最后一条 `Input`（`trigger_turn` 无新输入时父节点为 Session 当前位置），其 `turn_start`（`TurnStartMeta`）记下接受时间、agent 名、模型、provider、推理档位、执行限制、配置摘要、触发渠道（`trigger_channel`）与本次写事务内随本轮一并写入的输入节点列表（`input_nodes`，`trigger_turn` 为空，不代表本轮独占的模型上下文）。系统提示与工具目录按摘要写入配置表，表中已有同一摘要时直接复用。项目绑定取自 Session 记录，不另存。
- TurnId 索引：TurnId 指向这个 `Step 0` 节点。
- Session 记录的当前位置指向预留的 `Step 0`，并更新 `updated_at`（写入时再核对一次项目绑定、设置版本与 `expected_position`）。

存储层幂等与服务端准入层的职责分离：在存储层（`accept_turn` 与 `trigger_turn`）写事务内，`TURN_INDEX` 幂等匹配位于 `settings_version` 与 `expected_position` 核对之前——若同一 `TurnId` 已存在且会话身份、项目绑定、触发渠道及 `turn_start.input_nodes` 对应输入节点的规范化完整保序片段（数量、渠道、文本和图片的顺序、出现次数及 `ImageRef` 摘要）完全一致，返回已接受轮次（`AcceptedTurn::Existing`，避免因该轮已前移 `session.current` 而误报位置冲突），任一项不符则返回 `StoreError::Conflict`；而在服务端准入层（`Backend::submit`、`Backend::trigger` 与 `execute_owned`），仍按 ADR 0008 §7 优先检查 `read.turn_node(turn_id).is_some()` 并立即返回 `Conflict(turn_id_used)`，客户端断连找回走按 `TurnId` 查询，不依赖重发请求。

这个事务提交是请求接受的持久边界。用户消息为 User 角色的有序文本与图片片段，大小与规范化规则见[对话数据与模型投影](conversation.md#用户图片与单轮输入规范化)和[输入与传输限制](concurrency.md#输入与传输限制)。

| 接受时停在哪里 | 已知事实 | 后台责任与用户下一步 |
| --- | --- | --- |
| 输入、绑定、设置版本、配置等在事务前被拒绝 | 尚未建立 Turn，也未发送 provider 请求 | 返回类型化拒绝；前端保留输入供用户修正。配置类拒绝给出的说明见[配置拒绝的原因](#配置拒绝的原因) |
| 事务 `commit` 返回错误 | 接受结果未知：事务要么完整生效，要么完全未生效 | 后台按[事务失败](concurrency.md#事务与一致性)关闭并重开会话库，不启动 provider；LocalTurn 按原 TurnId 查询找回，见[请求身份与找回](recovery.md#请求身份与找回) |
| 事务已提交 | 请求已接受，原用户消息及冻结事实已保存 | 后台执行并关闭原 Turn；读回这一轮或转交回执失败时回复接受结果未知，LocalTurn 按原 TurnId 查询找回；之后的失败与取消走相应关闭路径，进程退出时 Turn 停在已写入的进度 |

## 执行配置冻结

后台在准入时读取当前会话设置与本轮工具目录，冻结进这一轮。冻结把会话下一轮的配置固定为这次 Turn 使用的确定值，使执行中的一轮不受后续设置变更的影响。provider 配置、模型元数据与凭据是后台持有的全局状态，不冻结：请求网关每次请求时按当前值解析，见[模型接入合同](../llm/README.md#组成与归属)。前端只交出配置或提交请求，不读取 profile、provider 配置、元数据或凭据。

冻结配置的来源：

- **会话设置。** 会话库中的 `SessionSettings`（含 `EffectiveProfile`、内联系统提示、当前的模型与推理档位）；profile 文件的查找、加载与档位规则在 `configure` 中完成，见[会话设置](settings.md#configure-的计算基准与保存)与[档位规则](settings.md#档位规则)。
- **provider、模型、元数据与凭据。** 会话设置中的 `ModelRef` 与 `Effort`；提交准入时先核对模型非空，再由 `GatewayTurn::prepare` 在一次准备中读取当前全局配置，核对 provider 与模型处于 `ready`（满足声明、凭据与端点校验，见[可用性判定](../llm/models.md#可用性判定)），并以严格模式复核会话设置中的推理档位受该模型支持。输出上限、推理预算与凭据本身不在接受时冻结，由请求网关每次请求时按当前状态取得，见[元数据的来源与合并](../llm/models.md#元数据的来源与合并)与[凭据](../llm/credentials.md#凭据)。
- **工具目录。** 接受事务前由注入的 `ToolExecutor::open_turn(session_id, workspace)` 打开本轮 `TurnTools`，把给出的 `ToolSpec` 列表转换为 `ToolCatalogSnapshot` 冻结进配置表；生产后台默认注入空目录的 `NoTools`，冻结目录为空，发给模型的请求不带工具定义（见 [ADR 0009](../../adr/0009-remove-legacy-lancet-tool-executor.md#2-工具执行收窄为-toolexecutor)）。
- **TLS 根证书。** 后台启动时载入，见[配置来源与后台启动](#配置来源与后台启动)。

`FrozenTurnConfig` 是协调层在接受时构造的非秘密执行事实，供执行、结果投影、`log` 显示使用：agent 名、模型、provider、推理档位和执行限制记在 `Step 0` 的 `turn_start` 元数据中，其余按内容摘要写入配置表。

| 字段类别 | 来源 | 冻结时点 | 接收/持有者 | 是否持久化 | 用途 |
| --- | --- | --- | --- | --- | --- |
| 会话设置 | `configure` 解析并写入的 `SessionSettings` | `configure` 时保存，接受事务前读取 | 会话库、执行核心 | 是，在会话设置表中 | 提供下一轮的 agent 快照、系统提示、模型与推理档位 |
| 凭据 | `auth.json` | 不冻结；请求网关每次请求时取得，SIWC 的 access token 按需刷新，见[刷新](../llm/credentials.md#刷新) | 请求网关，只在内存中 | 否 | 认证 provider 请求 |
| TLS 根证书 | 后台启动时载入的内容 | 后台启动时 | 请求网关与 provider 连接 | 否 | 验证 TLS 连接 |
| `FrozenTurnConfig.agent_name/model/provider/effort` | 会话设置与 `GatewayTurn::prepare` 核验结果 | 接受事务前 | TurnCoordinator、`Step 0` 的 `turn_start` 及投影 | 是 | 标明此次执行身份、模型与推理档位 |
| `FrozenTurnConfig.system_prompt` | 会话设置中的 `system_prompt` | 同上 | 模型请求、配置表 | 是 | 固定本 Turn 的系统指令 |
| `FrozenTurnConfig.catalog` | `ToolExecutor::open_turn` 给出的本轮 `ToolSpec` 列表（生产默认 `NoTools` 为空目录） | 同上 | 模型投影、调用登记验证、配置表 | 是 | 保存按工具名排序的 entries 及摘要；entry 含名称、不透明工具身份 `tool_identity`、描述、规范输入 schema（[ADR 0009](../../adr/0009-remove-legacy-lancet-tool-executor.md#4-会话库升版与存储收敛)）。模型请求使用同一份目录，`NoTools` 下不发送工具定义；回复含目录外工具名时按 `InvalidBatch` 整批拒绝 |
| `FrozenTurnConfig.limits` | 会话设置中 `profile` 的超时、重试次数及代码定义的步骤上限 | 同上 | 执行核心、`Step 0` 的 `turn_start` | 秒数与计数持久化，单调时钟 deadline 不持久化 | 限制后续 provider/Tool 启动，并解释尝试预算 |

持久冻结事实的类型由 `lattice-session` 维护，接受接线见[接受接线](../../../crates/lattice-server/src/turn/live.rs)。目录保存中立契约，provider wire 投影由 LLM 层按请求生成。

### 配置来源与后台启动

后台（`lattice-daemon`）使用启动它的宿主环境，在启动时读一次，此后不随请求变化，连接到同一后台的前端共用这份配置。部署后台的环境由 `systemd` 用户管理器与 `lattice.service` 提供；开发调试与隔离测试直接启动时继承启动进程的环境，适用范围见[宿主平台](../platform.md)。

| 项 | 来源 |
| --- | --- |
| 配置目录 | 后台环境中的 `$HOME/.lattice`；其中有 `providers.toml`、`auth.json`、`cache/`、`agents/`，以及可选 IM 组件使用的 `im/config.toml` 与 `im/auth.json`（见[IM 网关](../im.md)） |
| agents 目录 | 项目内的 `.lattice/agents` 与配置目录下的 `agents`，查找顺序见[会话设置](settings.md#configure-的计算基准与保存)；没有其他覆盖方式 |
| TLS 根证书 | 平台根证书，按 `rustls-native-certs` 的规则从后台环境加载，所以 `SSL_CERT_FILE`、`SSL_CERT_DIR` 有效 |

- **全局 agents 目录的权限。** 配置目录下 `agents` 中的 profile 只在可信时使用：`agents` 目录、`<名字>` 目录与 `agent.toml` 都属于当前用户，不可被同组或其他用户写入（权限与 0o022 无交集，所以默认的 0755 目录与 0644 文件可用），路径的最后一段不是符号链接。外部系统提示文件位于全局 agents 目录内时，按同一规则检查。发现属主不符、同组或其他用户可写或是符号链接时，按配置错误拒绝并说明原因，不自动修改。只检查路径的最后一段，上级目录中的符号链接（例如指向别处的 `$HOME`）不受影响。项目内的 `.lattice/agents` 属于所在工作区，不做这项检查。

- 后台启动时载入 TLS 根证书，保存在内存中直到退出。个别证书文件读不出时只记 WARN，其余照常使用。单张过大或无法按 rustls 信任锚规则解析 DER 的证书跳过并记 WARN，不占名额，也不计入 DER 总量；其余按加载顺序保留前缀，达到 1,024 张或 DER 总量 4 MiB 时停止并记 WARN，之后的根证书都不信任，由它们签发的 HTTPS 服务请求失败。按上述规则筛完一张可用的根证书都不剩（包括全部过大、全部无法解析或根本没有载入到证书）时，后台记为没有可用的根证书。没有可用的根证书时，后台照常启动、照常回答查询；所选 provider 的端点是 https 的，在接受前按配置错误拒绝并说明原因，http 端点照常放行；不回退到平台根。模型元数据刷新也需要 https，同样以“no usable TLS root certificates”拒绝。
- 请求不带配置来源。后台运行期间，前端环境的变化不影响它；要让新的环境生效，重启后台（如 `systemctl --user restart lattice`，或停止后重新运行 `lattice-daemon`）。同一用户的 CLI 与 TUI 按各自的 `HOME` 与 `XDG_STATE_HOME` 定位状态根下的 socket；前端与后台的状态根不一致时会报 `not_running`。
- 后台不清空、也不替换启动环境。
- 工作区 `.env` 不加载；环境变量不提供 key、endpoint 或模型，见[endpoint 的来源](../llm/providers.md#endpoint-的来源)。

### 配置安全边界

后台按 Turn 冻结会话设置中的 profile 与系统提示，执行中不重读配置文件，不切换共享环境或 cwd。provider 配置与凭据由请求网关每次请求时取得，SIWC 的 access token 在请求前按需刷新，见[模型接入合同](../llm/credentials.md#刷新)。凭据只在 `auth.json` 与后台内存中，不进入会话库、会话设置、公开 DTO、Debug、错误回显或日志。

请求网关持有后台启动时载入的 TLS 根证书内容，供各 provider 连接与元数据刷新使用。

### 配置拒绝的原因

配置错误按发生时点分为两处拒绝，用户由此知道该改哪里。配置由后台读取，报错面向的是配置的主人，所以后台把原始诊断经脱敏后带回前端；同一问题在 CLI 与 TUI 中给出同一句说明，`kind` 为 `bad_request`，CLI 退出 2：

- **`configure` 时拒绝**：profile 的查找、全局 `agents` 权限校验、未知或禁止的顶层节（如 `[lancet]`、`[tools]`）、TOML 解析与字段构造（给出文件路径、节名与字段名）、`[agent].name` 与所选不一致、系统提示文件缺失或超限、`providers.toml` 与模型元数据的解析失败，以及档位规则拒绝（模型为空时给出了 `effort`，或模型不支持所求档位，诊断来源为 `(from --effort)`、`(from [agent].effort in <路径>)` 或 `(from session settings)`，见[档位规则](settings.md#档位规则)）。
- **提交时拒绝**：会话设置中的模型为空，`providers.toml` 或 `auth.json` 解析失败，provider 与模型未满足可用性要求（未声明、未录入 API key、未登录 ChatGPT 或配置无效），没有可用的根证书时所选 provider 的端点是 https，全局配置或元数据变更后模型不支持会话设置中的推理档位（诊断来源为 `(from session settings)`），以及当前路径历史或本轮输入包含图片而目标模型明确不支持图片输入。

说明由 [`ConfigRejection`](../../../crates/lattice-server/src/config_rejection.rs) 承载。它只有一个构造入口，文字在其中经 [`lattice-redact`](../sanitization.md) 执行脱敏与单行规整：已知值取自 `auth.json` 中的全部凭据值并采用 `KnownSecretPolicy::MinChars(8)`（跳过不足 8 个字符的短值），形状规则采用 `ShapePolicy::Full`，被替换处写作 `[REDACTED]`；完整脱敏流水线与 7 条形状规则见[文本脱敏与诊断规整](../sanitization.md#规则)。凭据只保存在 `auth.json`，profile 与 `providers.toml` 都不存放凭据。

TOML 解析错误给出路径、行号与解析器的错误描述，不附源码行。说明是单行文字：控制字符换成空格，空白折叠，最多 1024 个字符，超出时以 `…` 截断。

以下拒绝保持固定文本：提交输入超限或无法解析、首步模型请求超过 `32 MiB` 本地请求体预算（保留 `lattice-llm` 给出的固定说明）、持久配置校验，以及后台其余的 `ApiError::BadRequest(String)`。

## 模型请求与执行预算

一次 provider 请求以 `ModelAttemptKey` 标识，包含 TurnId、步骤序号和该步骤的尝试序号。一次尝试对应一个被 provider 接收的请求：HTTP 库对 provider 明确没有处理的请求的重发（复用的空闲连接在请求发出前已被服务端关闭；HTTP/2 `GOAWAY(NO_ERROR)` 或 `REFUSED_STREAM`，RFC 9113 §8.7）计入同一次尝试，不另记尝试，只在日志中留下记录，见 [`lattice-llm`](../../../crates/lattice-llm/AGENTS.md)。协调层每次先在 Step 节点新增这次尝试并提交，此时它是 `Sent`，停在这里的结论为 `Stopped { ProcessExit }`；再让 ModelStepDriver 打开和消费流。暂行写法（见 #331）：尝试前重新解析配置失败时，仍写入一次 `Sent`，provider id 取自模型引用，协议取本 Turn 最近一次成功解析的结果，随即以不可重试的 `ProviderError` 结束且不发送请求。每步实际发送模型请求前，`stream_chat` 仍执行与准入预检同一入口的 `ResolvedRequest::check_request` 检查（不读取图片字节）：若目标模型不再支持当前路径历史中的图片，或工具结果追加导致编码后的请求体超过 `32 MiB` 本地请求体预算，均不发起 HTTP 请求，直接以不可重试的 `ProviderError` 结束本次尝试并关闭 Step 与 Turn，提示[发送前检查与大小限制](../llm/protocols.md#发送前检查与大小限制)规定的固定说明。请求结束时，把这次尝试推进到 `Ended`，带上实际终态：

```text
AttemptEnd = Completed { step, finish_reason }
           | Stopped { cause, partial_text }

cause = ProviderError { retryable }
      | Cancelled
      | Deadline
      | OutputLimit
      | InvalidBatch
      | ProcessExit
```

`finish_reason` 的归一规则见[适配器的职责](../llm/protocols.md#适配器的职责)，持久可选值与读取时的结局推导见[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)。

| 尝试结果 | 保存什么及下一动作 |
| --- | --- |
| `Stopped { ProviderError { retryable: true } }`，该步骤尝试预算未尽 | 同一事务写入终态与等待时长，等待后以下一尝试序号请求。等待时间取冻结的指数退避与 provider 建议等待（`retry-after-ms` 或 `retry-after`）中较长者；`max_delay_ms` 只限制指数退避，不限制建议等待。已收到多少流内容不影响重试资格，流在结束事件之前中断也可重试。事务提交后，视图推送这个 Step 的新值，条目中这次尝试带有重试提示，表示重试已经安排；下一次尝试开始时，条目中出现新的 `Sent` 尝试。等待期间收到取消或 Turn deadline 已到时停止发起新请求，按[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)以相应原因停止 |
| `Stopped`，原因不可重试，或可重试但该步骤尝试预算已尽 | 写入终态，同一事务以 `Stop` 关闭 Step，Turn 随之关闭，`cause` 取自该尝试。这次失败没有重试提示，失败原因由 `TurnSummary` 的 notice 统一说明，部分正文另有不完整标注 |
| provider 建议等待超过 60 秒，或不短于 Turn 剩余时间 | 该尝试记为 `Stopped { ProviderError { retryable: false } }`，立即以 `Stop` 关闭，不等到 deadline，也不截短等待后重发；诊断保留 provider 的原因与建议等待，用户看到的是限流而不是超时 |
| `Completed`，回复无工具调用 | 尝试终态、回复与 Step 的 `Finish` 关闭在同一事务写入，见[关闭 Step 与 Turn](steps.md#关闭-step-与-turn) |
| `Completed`，回复含工具调用 | 尝试终态与完整回复、调用槽位在同一事务写入，进入[调用槽位](steps.md#调用槽位)的执行 |
| 完整输出的批次校验失败 | 写入 `Stopped { InvalidBatch }`，整批拒绝、不重试，以 `Stop` 关闭 |
| 进程突然退出，实际结果未保存 | 这次尝试停在 `Sent`，结论为 `Stopped { ProcessExit }`；Step 停在 `Requesting`，结论同为进程退出，此后没有写入，见[执行者消失后的 Turn](recovery.md#执行者消失后的-turn) |

触发过重试的失败尝试留在 Step 节点里，连同为它安排的等待时长。带有等待时长的尝试就是安排过重试的尝试：Step 条目为每个这样的尝试带一条重试提示，Warn 级，文字取该尝试的诊断，并带上等待时长。视图与历史查询交付相同的重试记录。[TUI](../tui/README.md#持久对话与临时文字) 选择当前显示的正文。导致 Step 停止的那次尝试没有等待时长，不另给重试提示，失败原因由 Turn 结局的 notice 说明。

停止尝试将已收到的纯文本正文保存为 `partial_text: Option<String>`，按 UTF-8 字节计最多 `2 MiB`；空串归一为 `None`，非空正文原样保留（包括空白与换行）。推理、未完成工具调用和回放签名不进入 `partial_text`；工具只在完整有效回复后执行。诊断保存在 `AttemptProgressDetail::Ended.diagnostic`，公开 `AttemptEndDetail::Stopped` 同时给出 `cause`、`diagnostic` 与 `partial_text`。进程突然退出而停在 `Sent` 的孤儿尝试读作 `partial_text: None`，不从内存补写。实时观察、重连与历史查询都从持久尝试读取部分正文，前端在展示部分正文时标明不完整；模型投影见[回放与跨 provider 投影](conversation.md#回放与跨-provider-投影)。`Deadline`（Turn 墙钟上限）与 `OutputLimit`（单次回复字节上限）沿用现有门禁，只作为原因记录；它们的数值与粒度由 [#222](https://github.com/Skyline10124/lattice/issues/222) 另行裁决。

模型步骤上限为 32，profile 不能放宽。每步尝试数由 profile 冻结，最多 11 次，重试不额外消耗模型步骤。达到步骤上限时保留此前已写入的节点，以步骤级原因 `Stop` 关闭 Turn。

流组装按 UTF-8 字节持续计量：

| 对象 | 协议上限 |
| --- | --- |
| 单 ToolCall 参数 | 1 MiB |
| 助手正文 | 2 MiB |
| reasoning | 2 MiB |
| 一次尝试总量：正文、reasoning、各调用的参数、工具名与 provider call ID，以及各片段的回放状态之和 | 16 MiB |

参数在流式阶段按收到的原文计量；回复结束、参数解析为规范对象后，规范形式比原文长的部分补入总量。同一元数据重复给出相同的值时不重复计入。超限立即停止消费，记录 `OutputLimit`。写入会话库时按同一算法、同一组常量对完整回复独立核对一次，参数按规范形式计量；这是持久边界上的检查，超限的回复不写入。这些是对话协议与组装器的限制，计量类型在 [`lattice-conversation`](../../../crates/lattice-conversation/src/lib.rs)，不能解释为容量或延迟的测量结论。

Turn 的单调时钟 deadline 在接受事务提交后开始，限制后续 provider 请求与 Tool 分发。槽位结果与 Step 关闭等必要写入不受 Turn deadline 约束；后台重启后不继续执行未关闭的 Turn，也不重建剩余执行时间。每次尝试分别保存按[用量换算](../llm/usage.md#用量换算)得出的用量：输入、缓存读、缓存写、输出与其中的推理，各项都可以缺失，缺失表示未报告；失败与重试尝试的已知用量也保留。每次尝试同时保存请求网关给出的 `usage_kind` 与可选 `cost`（`CostEstimate { usd, exact }`，未知为 null），Turn 的 Complete 或 Partial 由保存的尝试判定与汇总溢出派生，见[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)。费用结果的含义见[费用估算](../llm/usage.md#费用估算)。
