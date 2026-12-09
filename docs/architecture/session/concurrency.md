---
status: active
---

# 会话存储与并发

> 所属领域：[会话与 Turn](README.md)

## 会话库与项目绑定

会话事实全部位于全局会话库 [`lattice.redb`](../storage.md#私有状态根)，由 `lattice-session` 维护表定义、值格式版本与业务不变量。库中的记录集合见[表、读取范围与 rewind](README.md#表读取范围与-rewind)。

Session 永久绑定产品组合层提供的规范项目路径（[`ProjectPath`](../storage.md#项目绑定)），执行请求的规范工作区必须与该绑定一致。提交端保留规范 SessionId，输入或显示中的缩写由公开 API 解析。

会话库只在 `configure(New)` 创建新会话的路径上首次创建；打开不初始化、不修复。状态根下存在 `sessions.git` 或 `projects/*/invocations.git` 时打开失败并指出路径，由人删除或存档。创建、打开与格式版本规则由[存储合同](../storage.md#会话库)维护。

## 事务与一致性

每次推进是一个写事务，使用 `Durability::Immediate`：`commit` 返回时事务已持久，已提交的事务对之后开始的读事务可见，读者不会看到尚未持久的提交；使用条件见[存储合同](../storage.md#会话库)。一个事务内的多条记录一起生效或一起不生效，所以跨记录的关系，如“以 `Continue` 关闭的 Step 与预留的下一个 Step”“槽位与 InvocationId 索引”，在任何读事务中都成立。

- 写事务内只做会话库读写，不等待模型、Tool、网络或其他锁；阻塞的库操作在 `spawn_blocking` 等阻塞执行边界内完成，不跨 await 持有写事务。
- 读者用读事务取得一致快照，不需要锁。
- **事务失败**：redb 的 `commit` 错误分两类。`TransactionPoisoned` 表示事务已回滚、库仍可开始新事务，但引起它的存储错误可能仍在库中；其他错误表示事务可能已持久、不能当作已回滚，库随后拒绝新的写事务。本项目的策略对两类一律保守处理：后台停止在该库上的全部写入，正在执行的 Turn 停止启动新的 provider 请求或 Tool 调用，后台关闭并重新打开会话库，以读到的记录为准；仍未关闭的 Turn 停在已写入的进度，见[执行者消失后的 Turn](recovery.md#执行者消失后的-turn)。停机排空超时时，会话库同样停写并进入终态，保持停写至进程退出，跳过重开；见[停止后台](recovery.md#停止后台)。

## 操作锁

| 操作与执行者 | 锁和范围 | 持有期及返回 Busy 的原因 |
| --- | --- | --- |
| 执行核心的 live Turn（`submit` / `trigger`） | 会话 Owner 槽、全局 Owner 槽（上限 32）与独占 `SessionExecutionLock` | 覆盖准入（含首步请求预检与接受事务）至整个 Turn 收尾；以下任一情况非阻塞返回 Busy：全局 Owner 总数已达上限 32、同会话已有 Owner、或 `SessionExecutionLock` 被占用 |
| `feed`、`context_op` | 会话无身份 Owner 槽、全局 Owner 槽（上限 32）与独占 `SessionExecutionLock` | 覆盖输入/操作核验与节点追加写事务，与 live Turn、`configure`、`rewind` 及草稿清理互斥；同会话已有 Owner、全局 Owner 总数已达上限 32，或 `SessionExecutionLock` 被占用时返回 Busy |
| `configure`（`New` 与 `Existing`） | 会话无身份 Owner 槽、全局 Owner 槽（上限 32）与独占 `SessionExecutionLock` | 覆盖配置解析与会话设置写事务，与 live Turn、`feed`、`context_op`、`rewind` 及草稿清理互斥；同会话已有 Owner、全局 Owner 总数已达上限 32，或 `SessionExecutionLock` 被占用时返回 Busy |
| `rewind` | 会话无身份 Owner 槽、全局 Owner 槽（上限 32）与独占 `SessionExecutionLock` | 覆盖该写操作，与 live Turn、`configure`、`feed`、`context_op` 及草稿清理互斥；同会话已有 Owner、全局 Owner 总数已达上限 32，或 `SessionExecutionLock` 被占用时返回 Busy |
| 草稿清理 | 逐候选占用会话无身份 Owner 槽、全局 Owner 槽（上限 32）与独占 `SessionExecutionLock` | 覆盖单个逾期草稿会话的复核与删除；全局 Owner 总数已达上限 32、该会话已有 Owner、该会话有活跃 `watch` 观察者，或 `SessionExecutionLock` 被占用时跳过该候选 |
| `watch` | 观察者许可（上限 32）与会话库读事务 | 观察连接存活期间持有许可，不取执行锁；观察者许可已满 32 时返回 Busy。目标会话存在无 Turn 身份的 Owner 时，先等待其结束再登记与读取 |
| `head` | 会话库读事务 | 不占观察者许可，不取执行锁；目标会话存在无 Turn 身份的 Owner 时先等待其结束再读取，不返回 Busy |
| `list`、`log`、`turn`、`usage`、`history`、`inspect` 读取 | 会话库读事务 | 不取执行锁、不占观察者许可，不等待 live Turn 排空，不返回 Busy |
| 后台准入 | Backend 短临界区 | 串行管理 Owner 槽位、草稿清理占位与 `watch` 观察者登记，释放后才执行配置 I/O、provider、存储或整段 Turn |
| 会话库写入 | 该库的写事务 | 库保证同一时刻只有一个写事务；覆盖单次推进、设置写入或草稿删除 |

不同 Session 的执行锁独立，同项目不同 Session 的模型执行可以重叠。涉及多类锁时先取 SessionExecutionLock、再进入会话库写事务；锁序与释放规则由[存储合同](../storage.md#锁与并发语义)维护。

## 会话状态与草稿清理

```mermaid
stateDiagram-v2
    [*] --> 草稿会话: configure(New)
    草稿会话 --> 草稿会话: configure(Existing)
    草稿会话 --> 已使用会话: 写入首个非根节点（feed / context_op / submit / trigger）
    草稿会话 --> [*]: 逾期清理删除
    已使用会话 --> 已使用会话: configure(Existing) / feed / context_op / 接受新轮 / rewind
```

- **草稿会话与已使用会话**：草稿会话是整棵树只有根节点 `(S, 0)` 的会话。判断时检查该会话节点范围的最大键是否为 `0`，不看 `Session.current`；`rewind` 回到根节点的已使用会话仍有历史节点，属于已使用会话。接受第一轮之后，会话成为已使用会话；后台不删除已使用会话。
- **清理触发**：每次 `configure(New)` 请求处理完、尝试写出回复之后，后台启动一次异步草稿会话清理。不论 `configure(New)` 成功还是被拒，也不论回复是否写出成功，都会触发。后台没有周期性的清理计时器。以下情况跳过清理：后台正在停机、会话库尚未初始化、或会话库写入已停用。
- **逾期期限**：Session 记录的 `updated_at` 严格早于“清理开始时的当前 UTC 时间减 24 小时”。
- **候选检查**：后台先扫描满足逾期期限的草稿会话候选，再逐个检查以下四个条件，任一不满足就跳过该候选（遇到需要重开会话库的存储错误或任务异常时终止本轮剩余候选）：
  1. 全局 Owner 总数未达上限 32；
  2. 该会话没有 Owner；
  3. 该会话没有观察者，即没有活跃 `watch`；
  4. 占用无身份 Owner 槽之后能非阻塞取得 `SessionExecutionLock`。
- **删除事务**：取得执行锁后，写事务再核对一次整棵树仍只有根节点、`updated_at` 仍早于上述期限；核对通过后在同一事务中删除这个草稿会话，删除的记录见[保留、索引与演化](../storage.md#保留索引与演化)。
- **与 `watch` 及停机的并发**：清理的占位与 `watch` 的登记在准入锁内串行。已有 `watch` 时清理跳过该会话；`watch`（以及 `head`）遇到正在清理的会话（即无 Turn 身份的 Owner）时，等待清理结束再登记和读取。后台停机排空期间在 `drain_timeout` 内等待进行中的草稿清理结束，见[停止后台](recovery.md#停止后台)。

## 范围与禁止事项

| 对象与条件 | 边界、理由及可采用流程 |
| --- | --- |
| 前端与观察连接 | 不持有后台执行生命周期，释放观察不取消任务；需要取消时发送原身份 cancel，需要停止时显式 stop |
| Turn 持久协调 | Backend/Owner 只接管和监督，不建立第二个持久 Turn 状态机；产品执行和关闭经 TurnCoordinator 与会话库 |
| 已接受请求 | 不删除或当作未发生，不另建请求账本或持久双写；保留原身份，按 TurnId 查询找回，执行者消失后保留已写入的进度 |
| 模型/Tool 重试 | 模型只按原因与尝试预算重试；执行者消失后不请求 provider、不重执行 Tool，避免重复外部效果 |
| 已写入的节点 | 已使用会话中，只有末端未关闭的 Step 由执行它的协调层改写，其余节点不修改、不删除；退回只移动当前位置。草稿会话逾期后可连同根节点整体删除，见[会话状态与草稿清理](#会话状态与草稿清理) |
| 会话事实的保存位置 | 接受之后发生的事只写在节点上：不为同一事实另设记录，也不在读取时从别处补齐。`TurnSummary`、重试提示等读取投影从节点得出 |
| 对话与会话领域 | conversation 不持有存储、运行时、HTTP 客户端或身份生成器；session 只接收组合层提供的项目绑定，不从进程 cwd 推导 |
| 配置与凭据 | 后台读取，前端只交选择；endpoint 只来自内置表与用户全局的 `providers.toml`，凭据只在 `auth.json` 与后台内存中，见[模型接入合同](../llm/providers.md#endpoint-的来源) |
| 文件与跨库效果 | 退回不修改文件，取消/超时/断连不推定效果未发生，也不提供跨库事务或回滚；文件恢复不在本合同提供 |
| 锁与阻塞操作 | 不持会话库写事务反向取操作锁、不升级共享锁、写事务内不等待外部操作 |
| 部署与数据能力 | 本地 Linux 后台与本地持久化范围内工作；远程服务、HA、多进程访问会话库、真实数据迁移和逐 token 持久化不属于本合同；会话库格式升级见[格式升级](../storage.md#格式升级) |

## 输入与传输限制

下表分别列出既有协议上限和当前本地实现的资源上限。MiB/KiB 按二进制字节计量；列出的大小边界包含等于上限，超过才拒绝。没有容量或延迟测量足以证明这些数值的充分性，不把常量当作性能保证；新增本地上限的充分性仍待裁决。

| 对象/场景 | 度量、限制与触发行为 | 来源与证据范围 |
| --- | --- | --- |
| 新用户输入（文本与空输入） | User 消息全部 `Text` 片段的 UTF-8 字节之和最多 2 MiB，即 2,097,152 字节；按[保序规范化规则](conversation.md#用户图片与单轮输入规范化)剔除空文本片段并合并相邻文本后不能为空（纯文本、纯图片或图文交错均可），超限或为空在接受前拒绝 | 既有协议与 [ADR 0013](../../adr/0013-user-image-input.md#1-图片原语格式识别与单轮上限)；`lattice-conversation` 的 `MAX_USER_TEXT_BYTES` 与 `normalize_user_message`。文本上限源码解释为对齐助手正文上限，非测量结果 |
| 单张用户输入图片 | 原始字节长度须大于 0 且最多 3.75 MiB，即 3,932,160 字节（base64 编码后至多 5 MiB），且前 12 字节魔数须为 PNG、JPEG、WebP 或 GIF；否则拒绝 | [ADR 0013](../../adr/0013-user-image-input.md#1-图片原语格式识别与单轮上限)；`lattice-conversation` 的 `MAX_IMAGE_BYTES` 与 `ImageRef::from_bytes` |
| 单轮用户输入图片张数 | 单轮 User 消息最多包含 8 张图片（相同摘要重复出现按出现次数累计）；超过在接受前拒绝 | [ADR 0013](../../adr/0013-user-image-input.md#1-图片原语格式识别与单轮上限)；`lattice-conversation` 的 `MAX_USER_IMAGES_PER_TURN` |
| 单轮用户输入图片总字节 | 单轮 User 消息原始图片字节总和（按出现次数累计）最多 10 MiB，即 10,485,760 字节；超一字节在接受前拒绝 | [ADR 0013](../../adr/0013-user-image-input.md#1-图片原语格式识别与单轮上限)；`lattice-conversation` 的 `MAX_USER_IMAGE_TOTAL_BYTES` |
| 工具目录快照 | 按工具名排序 entries 的规范 JSON，最多 1 MiB，即 1,048,576 字节；新快照超限拒绝，已存快照不合法时报损坏 | `lattice-session` 的 `MAX_CATALOG_SNAPSHOT_BYTES`；ADR 0005 请求接受协议与 [ADR 0009](../../adr/0009-remove-legacy-lancet-tool-executor.md#4-会话库升版与存储收敛)。计量对象不是文件目录或 provider wire |
| 调用结果载荷 | Succeeded 载荷规范 JSON 最多 65,536 字节；超过时不保存正文，记录摘要与长度，内容不可用 | `lattice-session` 的 `MAX_TOOL_CONTENT_BYTES`；见[调用槽位](steps.md#调用槽位) |
| 有效 profile | `agent.toml` 最多 16 MiB，即 16,777,216 字节；system prompt 最多 2 MiB，Agent 名最多 128 字节，模型引用的 provider 部分最多 64 字节并按 `id` 规则校验、模型部分最多 4,096 字节；`schema_version` 为 1，仅接受 `[agent]`、`[prompt]` 与可选 `[llm]`（出现未知节如 `[lancet]`、`[tools]` 时拒绝加载）；`max_retries` ≤ 10，退避初始/最大值均 ≤ 60,000 毫秒且最大值不小于初始值，显式 `timeout_secs`（Turn deadline）为 1–86,400 秒；无效时在 `configure` 加载阶段按配置错误拒绝 | `agent.toml` 加载与文件上限见 [load.rs 的 load_agent_profile、MAX_PROFILE_FILE_BYTES 与 MAX_SYSTEM_PROMPT_BYTES](../../../crates/lattice-profile/src/load.rs)，Agent 名、超时与重试策略的领域类型构造入口见 [model/mod.rs 的 AgentName::parse、TurnTimeout::new 与 RetryPolicy::new](../../../crates/lattice-session/src/model/mod.rs)，模型引用的领域类型构造入口见 [model_selection.rs 的 ModelRef::parse、ProviderId::parse 与 ModelId::parse](../../../crates/lattice-conversation/src/model_selection.rs)。上限 86,400 秒由 ADR 0010 第 11 节确定，使超过 SIWC token 有效期的 Turn 成为实际用法；未设置时使用 300 秒，与观察 idle 分开；粒度与默认值由 #222 裁决 |
| provider 与 TLS 根 | key 见[模型接入合同的限制](../llm/README.md#限制)；模型名 ≤ 4,096 字节，base_url ≤ 8,192 字节；根证书 ≤ 1,024 个、单个 DER ≤ 65,536 字节、DER 总量 ≤ 4 MiB（过大或无法按 rustls 信任锚规则解析 DER 的单张跳过，不占名额也不计入总量；按加载顺序保留前缀，达到个数或总量上限即停止并记 WARN，之后的根证书不信任）；没有可用的根证书时 https 端点在接受前按配置错误拒绝，http 端点照常；接受时能发现的问题在接受前拒绝，执行中发现的按 `ProviderError { retryable: false }` 停止，诊断写明是配置问题 | 模型名上限与构造入口见 [model_selection.rs 的 ModelId::parse 与 MAX_MODEL_ID_BYTES](../../../crates/lattice-conversation/src/model_selection.rs)，base_url 上限见 [net-guard 的 MAX_BASE_URL_BYTES](../../../crates/net-guard/src/lib.rs)，根证书限制见 [client.rs 的 MAX_TLS_ROOTS 与 select_roots](../../../crates/lattice-llm/src/client.rs)；URL 禁止凭据、query、fragment 并通过 provider 网络策略校验 |
| 模型请求体 | 五种协议编码后的单次模型 HTTP 请求 JSON 最多 32 MiB，即 33,554,432 字节（本地内存预算，不代表远端服务上限）；接受前对本轮首步完整请求、每次步骤发送前对当次请求经同源序列化器精确计长，超过上限时都不读取图片字节、不发送请求：接受前超限返回 `BadRequest` 并给出固定说明，不写入会话树与 `blobs`；步骤执行中超限以不可重试的 `RequestBudgetExceeded` 记为本次尝试的失败，并关闭 Step 与 Turn | [encoding.rs 的 MAX_MODEL_REQUEST_BYTES](../../../crates/lattice-llm/src/protocol/encoding.rs)；规则见[发送前检查与大小限制](../llm/protocols.md#发送前检查与大小限制) |
| 模型 HTTP 传输 | 建连 30 秒、读空闲 30 秒；不设单独的请求总时限，流由 Turn deadline 约束，另有 86,400 秒兜底，与 Turn deadline 的上限一致；非 2xx 正文最多读 64 KiB，诊断最多 256 字符；provider 建议等待最多采纳 60 秒；HTTP 413 固定不可重试（忽略 `x-should-retry` 与 `Retry-After`，不附等待提示），在 256 字符单行上限内保留远端摘要与固定中文说明。每个 Turn 第一次请求时解析、校验并固定地址，Turn 内复用连接：交付结束事件前最多再等 0.5 秒、读 64 KiB 把响应体读完，连接才能回到连接池；连接或传输错误后重新解析。请求除认证、协议头（`anthropic-version`）与 `vertex` 配置 `quota_project` 时的 `x-goog-user-project` 外只带 `User-Agent: lattice/<版本> (linux <内核版本>; <架构>)`、`Accept: text/event-stream, application/json` 与 `x-client-request-id`（取 SessionId，provider 由此可知哪些请求属于同一会话） | [client.rs](../../../crates/lattice-llm/src/client.rs)、[transport.rs](../../../crates/lattice-llm/src/transport.rs) 与 [saga.rs](../../../crates/lattice-server/src/turn/saga.rs) 的 MAX_PROVIDER_RETRY_AFTER；256 依据 #265 收集的 146 条真实 provider 错误消息（整行 P90 为 252 字符），其余为实现常量 |
| IPC 帧 | 单帧 JSON payload 最多 16 MiB，不含 8 字节 magic 和 4 字节长度头；零长度或超限读取拒绝，编码超限拒绝；终端前端（CLI 与 TUI）发送前分别经 `check_turn_plan` / `check_feed_plan` / `check_context_op_plan` 调用 `encoded_submit_len` / `encoded_feed_len` / `encoded_context_op_len` 精确计算请求帧长度，超过时在本地以 BadRequest 拒绝，不发出请求，且 CLI 在本次命令需要的 `configure` 之前完成该预检 | [ipc.rs](../../../crates/lattice-ipc/src/ipc.rs) 的 MAX_FRAME、read/write、`encoded_submit_len`/`encoded_feed_len`/`encoded_context_op_len` 与 [turn_plan.rs](../../../crates/lattice-local/src/turn_plan.rs) 的 `check_turn_plan`/`check_feed_plan`/`check_context_op_plan`；请求（含 `submit`、`feed`、`context_op`）的 JSON 正文须装入单帧，超过单帧的响应由连接层分片传输 |
| IPC 等待 | 单帧 socket 写入最多 5 秒，超时返回传输错误和回执可能未知；后台首请求整帧读取最多 10 秒，超时结束该连接处理。登录后续帧等待首字节不限时，首字节到达后须在 10 秒内完成该帧；人类授权等待不使用观察 idle 时限 | 同文件 WRITE_TIMEOUT、LOGIN_FRAME_TIMEOUT 和 [server.rs::connection](../../../crates/lattice-server/src/local/server.rs)，不是 Turn 总时限 |
| 后台资源槽 | 同时处理连接最多 64，满时关闭新接入连接；观察者许可最多 32，不足返回 Busy，`head` 等查询不占观察许可；已接管 Owner 最多 32，准入不足返回 Busy | server.rs 的 serve、Backend::new/claim、Owner::new。限制各自对象，观察者额度为查询/取消留连接空间，不承诺延迟 |
| 内存观察状态 | 每个正在执行的 Turn 一份当前尝试的段列表，受助手正文与 reasoning 上限约束，至多约 4 MiB，同时进行的 Turn 受 Owner 上限约束；每个观察者一份待推送条目的集合与文字的已发位置，受观察者许可约束 | 见[观察与重连](recovery.md#观察与重连)；段列表保存共同回复累积器发出的显示增量，与它组装的完整回复共享来源 |
| 客户端观察 idle | 当前位置那一轮有 Owner 执行时，300 秒没有任何推送即终止当前观察，交付连接诊断，保留已知结局；会话空闲时不计时；每次建连及收到推送重置期限 | [STREAM_IDLE_TIMEOUT_SECS](../../../crates/lattice-local/src/operation.rs) 与 [LocalClient](../../../crates/lattice-local/src/client.rs)；与后台执行及收尾独立 |
| 客户端取消回执 | 每次 Cancel 最多等待 5 秒，超时为 Unknown；一次补发条件由[客户端意图与退出交接](recovery.md#客户端意图与退出交接)限定 | LocalTurn 的 drive_cancel；两个前端共用 |
| 首次取消时提交仍在途 | 从首次取消起等待提交回执 5 秒，到期报告提交结果不明，原提交任务继续接收迟到回执；提交连接断开后才按 TurnId 查询 | LocalTurn 的 run / handoff_submission；不是普通提交总时限，也不自动重发请求 |
| 取消后的退出交接 | detach 最多使用 5 秒交接控制回执，Taken 可提前返回；同一取消意图已完成上述未知交接且无在途 Cancel 时，直接结束交接而不等待第二个窗口 | LocalTurn 的 detach / run；普通退出不新增取消。这些是客户端等待预算，不承诺后台完成、阻塞配置 I/O 或 runtime shutdown 在五秒内结束 |

模型流限制见[模型请求与执行预算](acceptance.md#模型请求与执行预算)。帧、页和字段校验提供有界传输，不提供有界解析内存的额外保证。
