# lattice-context 工作指引

纯同步、零 I/O 的模型上下文领域层：来源渠道、上下文输入、强类型上下文编辑，以及归约、校验、统计与模型投影，见 [ADR 0014](../../docs/adr/0014-model-context-domain.md)。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 根模块扁平重导出，子模块私有 |
| `src/channel.rs` | 来源渠道 `Channel` |
| `src/types.rs` | 上下文输入与 `ContextOp` / `ContextEdit` |
| `src/resolve.rs` | 单遍归约 `resolve()` 与编辑校验 `validate_op()` |
| `src/inspect.rs` | 有效上下文的客观统计 `inspect()` |
| `src/project.rs` | 模型历史投影：通用 `project()`，以及首步与工具续步的 `project_first_step()`、`project_continuation()` |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [ADR 0014](../../docs/adr/0014-model-context-domain.md)、[工程规范](../../docs/development/engineering.md) |
| 编辑原语、归约与不变量 | [ADR 0014 第 3 节](../../docs/adr/0014-model-context-domain.md#3-强类型-contextop-与确定性编辑原语)、[第 4 节](../../docs/adr/0014-model-context-domain.md#4-单遍扫描归约-resolve不变量与三个纯出口) |
| 依赖边界与纯数据白名单 | [Crate 职责与依赖边界](../../docs/architecture/crates.md#依赖边界门禁) |
| 用户输入规范化、回放签名与模型历史投影 | [对话数据与模型投影](../../docs/architecture/session/conversation.md#用户图片与单轮输入规范化)、[回放与跨 provider 投影](../../docs/architecture/session/conversation.md#回放与跨-provider-投影) |

## 约束

- 只依赖 `lattice-conversation`、`serde`、`serde_json` 与 `thiserror`；零 I/O、零 `async`、零存储、零 `unsafe`。
- 直接复用 `lattice-conversation` 的身份、图片引用、输入规范化、规范 JSON 与上限常量，不另立一套。
- `resolve()` 与 `validate_op()` 共用同一套归约与应用规则，保持纯函数确定性，以及协议成对、回放签名与同路径引用三条不变量。
- `inspect()` 只产出客观的字节与结构统计；请求大小预算与模型输入模态检查归 `lattice-llm`。
- 投影只产出对话；系统提示属于会话设置，由 `lattice-llm` 的协议适配器按目标协议写入请求。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-context` |
| 修改依赖项 | `cargo xtask crate-boundary` |
| 修改文档或链接 | `cargo xtask docs-check` |
