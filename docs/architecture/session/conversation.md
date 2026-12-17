---
status: active
---

# 对话数据与模型投影

> 所属领域：[会话与 Turn](README.md)

对话的类型与编码由 [`lattice-conversation`](../../../crates/lattice-conversation/AGENTS.md) 维护；本文给出它们对会话的约束。

## 有序消息与 ToolCall

消息由有序片段组成。模型生成、尚未登记的调用没有 InvocationId；协调层登记后为它分配 InvocationId，登记保留原片段顺序。

助手消息的片段按到达顺序保存正文、reasoning 与工具调用的交错：相邻同类内容合并为一段，工具调用排在它首次出现的位置。各协议解析器把增量交给同一个回复累积器，由它生成片段并投影显示增量。只有一个正文字段和一个 reasoning 字段的请求格式（如 Chat Completions），由 provider 投影在发请求时合并同类内容，同一 provider 的回放不受影响。

Tool 参数整理为规范 JSON 对象并计算摘要。有效调用要求参数是一个 JSON 对象，ToolCall 完整且不重复；单次完整回复最多 32 个 ToolCall。任一个调用无效或数量超限时拒绝整个尝试。完整的 reasoning 进入持久对话；停止的尝试按[模型请求与执行预算](acceptance.md#模型请求与执行预算)保存部分正文。

### 对话与投影边界

空串、数组、标量与畸形 JSON 都不能作为 Tool 参数。被拒绝的尝试不产生可执行调用或 InvocationId，它的助手正文也不作为成功消息。超限的批次不截断为可执行批次。这些限制让每个调用槽位始终对应一条完整有效的回复。

每次工具调用有六种可能的结局，投影形式见[调用槽位](steps.md#调用槽位)。

| 结局 | 载荷 |
| --- | --- |
| Succeeded | 完整 JSON 或超出保存上限时的 `OutputTooLarge` 摘要与长度 |
| Failed | `ToolError { code, message }`，其中 `code` 是字符串形式的机器错误码 |
| Cancelled、Deadline、NotExecuted | 无 |
| Indeterminate | 原因 `NoResult` 或 `Reported` |

### 工具结果投影

没有[子调用记录](steps.md#子调用记录)时，工具结果只投影[槽位结局与载荷](steps.md#调用槽位)对应的值 `R`。有记录时投影为 `{"content": R, "effects": E}`，即使 `E` 为空数组也保留这两项。整个结果按规范 JSON 编码，键按字节序排列。`inspect` 的 `tool_result_bytes` 计入完整投影的字节数。

`E` 按序号列出子调用。每项的 `call` 为 `<节点名>.<句柄>.<方法>`，`effects` 列出已知的外部效果。每条效果含 `handle`、`kind` 和 `changes`，每项变更含 `target`、`action` 和 `residue`，不含 `diff`。效果完整且为空的子调用整项省略，包括确定未执行的子调用。

效果不完整时，该项另带 `incomplete`，按表中第一个成立的条件取值。

| 条件 | `incomplete` | 已知外部效果 |
| --- | --- | --- |
| 停在 `Dispatched` 或结局为 `Indeterminate` | `indeterminate` | 有完整或截断摘要时列出其中的条目，否则为空 |
| 摘要截断 | `truncated` | 摘要保留的条目 |
| 摘要不可取 | `unavailable` | 空列表 |

若 `E` 的紧凑 JSON 超过 64 KiB（65,536 字节），在数组末尾加上 `{"omitted": n}`，保留连同该项在内能放下的最长前缀。`n` 是因大小限制省略的子调用项数。恰好达到上限时完整保留。

`ReplaceToolResult` 只适用于 Succeeded 和 Failed，只替换 `R` 中的载荷。`E` 由原始记录派生，随整次调用被 `OmitInvocation` 移出，或随整步被 `OmitNode`、`ReplaceStep` 移出。外部效果以 `E` 为准。

### 用户图片与单轮输入规范化

图片引用 `ImageRef` 由原始字节的 SHA-256、媒体类型（`png`、`jpeg`、`webp`、`gif`）与字节长度组成。媒体类型只按文件头魔数识别，忽略文件扩展名与外部声明的 MIME。

- **放置。** 图片只出现在用户消息中，且不带回放状态；助手、系统或工具消息含图片，或图片片段带回放状态时拒绝。会话库打开与全库校验时对图片引用的核对见[身份、版本与打开](../storage.md#身份版本与打开)。
- **上限。** 单张、单轮张数、单轮图片总字节与单轮文本的上限见[输入与传输限制](concurrency.md#输入与传输限制)。
- **保序规范化。** 用户消息只接受文字与图片片段：先核验单轮上限，再删去空字符串的文字片段（只删空串，不裁剪空白），合并删除后相邻的文字片段（不跨图片合并，图片的顺序与重复原样保留），结果不能为空。

## 回放与跨 provider 投影

每次尝试记录来源：协议与 provider `id`。适配层按[回放来源](../llm/protocols.md#回放来源)生成投影：协议与 provider `id` 都相同时保留 reasoning 和回放状态，否则去除。

- **来源不含 endpoint。** 同一 provider `id` 改了 `base_url` 之后仍回放此前的签名，新 endpoint 可能拒绝；要换 endpoint 时使用新的 provider `id`。
- **provider call ID** 在工具调用与工具结果两侧原样保留，切换协议或 provider 都不去除；旧历史缺少 ID 时省略对应字段，不合成 ID，由目标 API 判断是否接受。它只是 provider 协议材料，不参与会话登记或执行身份分配；跨 provider 投影不伪造目标 provider 的身份材料。
- **图片引用**是厂商中立的载荷，回放时按目标协议直接投影，不随来源裁剪。
- **回放材料**逐片段原样保留，单片段上限 64 KiB；片段正文为空时也保留回放状态。切回原来源时使用树中保存的原消息。

同一 Step 有完整回复时只采用完整回复。没有完整回复时，`lattice-context` 从后向前选取第一份非空的 `partial_text` 与该次尝试的停止原因。没有正文时跳过这一步。

选中的部分正文投影为无签名、不带工具调用的纯文本助手消息，末尾追加 `\n<lattice-interrupted cause="…">原因说明</lattice-interrupted>`。正文中每行忽略末尾 `\r` 和前导反斜杠后，若以 `<lattice-interrupted` 开头或恰为 `</lattice-interrupted>`，在原行前加一个反斜杠。标记与转义只在投影时生成，历史保留原文。

发给模型的对话是从根到当前位置的路径，经[有效模型上下文](README.md#表读取范围与-rewind)归约：存活的 `Input` 以 `<lattice-context>` 标签包裹并标注渠道与[上下文时间与时区](#上下文时间与时区)，全部 `ContextOp` 编辑已应用；连续多条用户输入由 provider 投影按适配器要求合并或原样传递。provider 投影是纯函数，不在请求时扫描或补齐缺失的结果。

发给模型的对话只有两种结尾：一轮的首步以存活的 `Input` 结尾；同一轮的后续步骤以上一步结尾，上一步含工具调用并以 `Continue` 关闭，每个调用都配有成功或失败的结果（见[调用槽位](steps.md#调用槽位)与[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)）。

### 上下文时间与时区

`feed` 与 `submit` 在接受输入时记录后台 UTC 接受时间，并按下列优先级冻结一份规范 IANA 时区与来源写入 `Input` 节点：

| `timezone_source` | 采用条件 | 投影示例 |
| --- | --- | --- |
| `user` | 调用方携带用户显式配置的时区偏好 | `<lattice-context channel="im/telegram:123" accepted_at="2026-12-12T17:15:00+08:00" timezone="Asia/Shanghai" timezone_source="user">` |
| `client` | 调用方携带客户端进程检测到的系统 IANA 时区（CLI / TUI） | `<lattice-context channel="cli" accepted_at="2026-12-12T04:15:00-05:00" timezone="America/New_York" timezone_source="client">` |
| `host` | 调用方未提供时区，后台能取得宿主机的系统 IANA 时区（仅代表运行环境） | `<lattice-context channel="cli" accepted_at="2026-12-12T01:15:00-08:00" timezone="America/Los_Angeles" timezone_source="host">` |
| `fallback` | 调用方与后台宿主机均无法确定有效 IANA 时区，固定取 `UTC` | `<lattice-context channel="cli" accepted_at="2026-12-12T09:15:00Z" timezone="UTC" timezone_source="fallback">` |

- `accepted_at` 取后台接受时刻（不取外部平台发送时间），按冻结的 IANA 时区（含夏令时规则）格式化为精确到秒的 RFC 3339 时间字符串，`timezone` 为 `UTC` 时使用 `Z` 后缀。存储层保留完整 UTC 时间戳精度。
- 从旧版会话库（格式版本 `11`–`13`）升级保留的 `Input` 节点没有历史时区快照，投影为 `<lattice-context channel="…" accepted_at="2026-12-11T23:59:59Z">`，不补写时区属性。
- 归约与投影是纯函数，不读取时钟或系统时区。`ReplaceInput` 与 `ReplaceImage` 保留原节点的接受时间与冻结时区，`OmitNode` 将时间与时区随节点一并移出；后续修改时区不影响已写入节点的投影。
