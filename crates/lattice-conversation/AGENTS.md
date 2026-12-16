# lattice-conversation 工作指引

provider 中立的纯数据对话类型：身份、结构地址、规范 JSON 与摘要、模型选择值、工具调用绑定、用量与字节计量规则，被 `lattice-context`、`lattice-session`、`lattice-profile`、`lattice-llm`、`lattice-agent` 与 `lattice-server` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开类型的重导出 |
| `src/finish_reason.rs` | 结束原因 |
| `src/identity.rs` | `SessionId`、`TurnId`、`InvocationId` 与 `NodeId` |
| `src/address.rs` | 消息、工具调用与模型尝试的结构地址 |
| `src/canonical.rs` | 规范 JSON 序列化 |
| `src/digest.rs` | 工具调用参数摘要 |
| `src/hex_digest.rs` | 32 字节摘要的十六进制编解码 |
| `src/effort.rs` | 推理档位 |
| `src/input_modality.rs` | 模型输入模态 |
| `src/image.rs` | 图片媒体类型识别与内容寻址引用 |
| `src/user_input.rs` | 单轮用户输入的上限校验与规范化 |
| `src/model_selection.rs` | `ProviderId`、`ModelId` 与 `ModelRef` |
| `src/message.rs` | 有序消息、部件语义与不透明回放材料 |
| `src/tool_call.rs` | 待登记与已绑定的工具调用及批次校验 |
| `src/limits.rs` | 回复字节计量与上限常量 |
| `src/outcome.rs` | 调用结局 |
| `src/subcall.rs` | 调用槽位内的子调用记录与回执摘要 |
| `src/tool_error.rs` | 工具执行失败载荷 |
| `src/result.rs` | 结构化工具结果、Step 内容与 Step 内调用和结果的配对校验 |
| `src/attempt.rs` | 模型尝试的中断与批次拒绝记录 |
| `src/stop_cause.rs` | 模型尝试与步骤的停止原因 |
| `src/usage.rs` | 用量、完整性与费用数据 |
| `src/history.rs` | 对话历史项，以及以首步或工具续步结尾的模型请求历史 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [对话数据与模型投影](../../docs/architecture/session/conversation.md)、[工程规范](../../docs/development/engineering.md) |
| 工具调用批次、绑定与结果载荷 | [Step 执行与结果保存](../../docs/architecture/session/steps.md#调用槽位)、[有序消息与 ToolCall](../../docs/architecture/session/conversation.md#有序消息与-toolcall)、[ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md) |
| 回复字节计量与上限常量 | [Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#模型请求与执行预算) |
| 回放材料 | [回放与跨 provider 投影](../../docs/architecture/session/conversation.md#回放与跨-provider-投影) |
| 用量、完整性与费用数据结构 | [用量、缓存与费用](../../docs/architecture/llm/usage.md#用量换算)、[关闭 Step 与 Turn](../../docs/architecture/session/steps.md#关闭-step-与-turn) |

## 约束

- 只依赖纯数据序列化、摘要与错误库，保持确定性的内存数据结构与校验逻辑。
- 身份解析、显示、serde、规范 JSON 与参数摘要决定持久与 wire 兼容性，它们的逐字节行为改动须由维护者确认迁移方案。
- 进入会话库的工具调用都来自通过批次校验的完整回复；待登记与已绑定状态用 typestate 区分。
- 流式阶段与持久边界共用同一套字节上限常量与计量规则。
- 本 crate 之外：流式回复组装、协议投影与费用计价由 `lattice-llm` 负责；`TurnId` 与 `InvocationId` 的生成由 `lattice-server` 负责；持久落盘与锁由 `lattice-session` 与 `lattice-store` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-conversation` |
| 修改公开对话类型、上限常量或用量结构 | `cargo test -p lattice-session`、`cargo test -p lattice-llm`、`cargo test -p lattice-server` |
