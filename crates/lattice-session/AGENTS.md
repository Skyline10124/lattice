# lattice-session 工作指引

维护全局会话库 `lattice.redb`、会话树同步领域事务、由持久进度推导的结论、历史与轮次详情只读查询及共享领域字段类型，被 `lattice-profile`、`lattice-server` 与 `lattice-cli` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 将 `store::current_format_version` 显式重导出为 `current_store_format_version`，并重导出领域字段类型、`SessionStore` 读写接口及 `test-utils` 测试辅助 |
| `src/model/mod.rs`、`src/model/project_path.rs` | 独立于存储机制的纯数据领域类型（`AgentName`、`TurnTimeout`、`RetryPolicy`、`ProjectPath`）与构造校验 |
| `src/store/mod.rs`、`src/store/types.rs` | `current_format_version` 读取私有 `codec::VERSION`、`SessionStore`（含幂等写闸 `disable_writes`）、`SessionRead`、`SessionExecutionLock`、`ToolReply`、槽位详情状态（`SlotDetail`、`SlotState`、`SlotReason`）与错误 |
| `src/store/input.rs` | 受检单轮输入 `TurnInput` 与输入片段 `TurnInputPart`（图片字节校验、按摘要去重与保序规范化） |
| `src/store/binding.rs` | 调用槽位绑定事实（`InvocationBinding`、`BindingIdentity`），经 `store` 导出 |
| `src/store/codec.rs`、`src/store/open.rs`、`src/store/validate.rs` | redb 9 张表（含图片字节表 `blobs` 与第 9 张派生元数据表 `blob_meta`）、`32 MiB` 页缓存上限与格式版本 `14` 编解码、首次创建与严格打开、存在 `sessions.git` 或 `invocations.git` 时的拒绝及全库跨记录一致性校验（打开时核验 `blob_meta` 与 `blobs.len()` 一致而不读 `blobs` 数据页、`Input` 与 `ContextOp` 载荷及 `ImageRef` 核对、经 `Node::path_record` 纳入停止正文，按增量可回溯游标单遍显式栈 DFS 线性覆盖全树全部 `ContextOp` 与无前置输入独立触发 `Step 0` 的父链非空有效上下文校验） |
| `src/store/write.rs`、`src/store/close.rs` | 单步 `Durability::Immediate` 领域写事务（`feed_input`、`apply_context_op`、`trigger_turn`、`accept_turn` 均支持 `expected_position` 核对；`trigger_turn` 与 `accept_turn` 中 `TURN_INDEX` 幂等匹配优先于 `settings_version` 与 `expected_position`；含图操作先查 `blob_meta` 去重并在同事务追加写入 `blob_meta` 与 `blobs`；草稿会话整体删除 `delete_draft`），`ToolReply` 终态准备（`prepare_terminal`），以及从持久 `progress` 推导尝试、槽位与 Step 结论的纯函数；`StepEnd::Finish` 按结束原因、回复部件语义与步骤序号纯读取推导 Turn 结局，规则见[关闭 Step 与 Turn](../../docs/architecture/session/steps.md#关闭-step-与-turn) |
| `src/store/read.rs`、`src/store/local.rs` | 两条独立读路径：面向人类与审计的原始历史/列表投影（`log`、`usage`（按 `start_node` 标识轮次）、`view`、`history`（返回扁平 `ConversationEntry` 与显式 `has_more` 边界）、`entry`、`turn_detail`、`attempt_is_sent`，其中 `log`/`usage` 采用扁平轻量结构零缓冲跳过对话与配置正文，`log` 以 `StepFinishReply` 提取结束步语义标志并共用结局推导）与面向模型请求的归约上下文读路径（`effective_context`、`effective_context_with_pending`、`inspect_context`），以及 `with_blob` 读时核验版本头/魔数/长度/SHA-256/元数据并借用图片字节（含 `test-utils` 下的 `blob_count`）与按会话或 Turn 范围加载记录 |
| `src/store/settings.rs`、`src/store/config.rs`、`src/store/hex_digest.rs` | 会话设置（`SessionSettings`、`SettingsVersion`、`EffectiveProfile`）、系统提示与工具目录（`tool_identity`）的内容摘要配置表及十六进制摘要编码 |
| `src/store/upgrade.rs`、`src/store/migrations.rs` | 格式升级：只读元信息的格式查询 `query_store_format`（目录中已有同名副本时返回 `BackupExists`）、转换登记表 `REGISTRY`（保留起点 `MIN_UPGRADE_VERSION` 为 `11`；`11 → 12` 为历史已完成尝试补入 `"finish_reason": null`，`12 → 13` 流式扫描旧 `blobs` 重建 `blob_meta`，`13 → 14` 为历史停止尝试补入 `"partial_text": null`）与升级 `upgrade_store`（写副本前拒绝同名文件，统一使用 `32 MiB` 页缓存，在单个写事务中转换并做整库严格校验，区分提交前失败、提交成功与提交返回错误，成功后清理其他版本的副本） |
| `src/store/tests.rs`、`src/store/tests/`、`tests/open_rss_measurement.rs` | 会话库单元测试入口与共享夹具（子模块按编码、事务、读取投影等行为组织），以及 `#[ignore]` 的 240 MiB / 960 MiB 独立子进程打开常驻内存测量测试 |
| `tests/fixtures/store-format/` | 每个格式版本一份 redb 夹具与按当前版本表达的预期结果，由 `src/store/tests/upgrade_gate.rs` 的 `store_format_upgrade_gate` 检查；忽略的 `generate_current_version_fixture` 在递增格式版本时手动运行，为新版本生成夹具，不覆盖已有文件 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [会话与 Turn](../../docs/architecture/session/README.md)、[私有存储与持久化](../../docs/architecture/storage.md#会话库)、[工程规范](../../docs/development/engineering.md) |
| Step 预留、调用槽位与关闭结论 | [Step 执行与结果保存](../../docs/architecture/session/steps.md)、[重开、取消与未完成状态](../../docs/architecture/session/recovery.md#执行者消失后的-turn) |
| 事务、锁与故障重开 | [会话存储与并发](../../docs/architecture/session/concurrency.md) |
| 格式查询、升级与转换登记 | [格式升级](../../docs/architecture/storage.md#格式升级)、[ADR 0015](../../docs/adr/0015-retain-sessions-across-store-format-upgrades.md) |
| 会话设置与用量查询 | [会话设置](../../docs/architecture/session/settings.md)、[当前路径的用量查询](../../docs/architecture/session/operations.md#当前路径的用量查询) |
| 存储演化背景与验证分层 | [ADR 0006](../../docs/adr/0006-tree-session-and-global-redb-store.md)、[ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md)、[测试工程](../../docs/development/testing.md) |

## 约束

- 停止正文的持久化与公开详情遵循[尝试规则](../../docs/architecture/session/acceptance.md#模型请求与执行预算)；`Node::path_record` 按[模型投影](../../docs/architecture/session/conversation.md#回放与跨-provider-投影)转换，日志与用量查询跳过 `partial_text` 正文。
- `SessionStore` 封装全部 redb 表与 `Durability::Immediate` 写事务，对外只提供窄领域接口；测试辅助限定在 `#[cfg(test)]` 或 `test-utils` feature 下供下游 `dev-dependencies` 启用，确保生产路径全部经领域事务读写，见[会话库](../../docs/architecture/storage.md#会话库)。
- `Session` 在创建时永久绑定调用方传入的规范项目路径 `ProjectPath`，见[会话库与项目绑定](../../docs/architecture/session/concurrency.md#会话库与项目绑定)。
- `open` 执行全库严格核验：旧格式库（含格式版本 `13` 及更早版本）与任何损坏的会话、类型、值版本、规范 JSON、`blob_meta` 图片元数据、`blobs` 与 `blob_meta` 条目数不符、节点图片引用、非法 `ContextOp`、独立触发 `Step 0` 的空父链有效上下文或绑定摘要均整库拒绝（打开时不读取 `blobs` 数据页，图片原始字节的版本头、魔数、长度与 SHA-256 改在 `with_blob` 读时核验，且全部 redb 句柄使用 `32 MiB` 页缓存上限）；派生索引（`turn_index`、`invocation_index`、`blob_meta`）随权威记录在同一写事务更新，见[身份、版本与打开](../../docs/architecture/storage.md#身份版本与打开)与[事务与一致性](../../docs/architecture/session/concurrency.md#事务与一致性)。
- 打开不转换格式，升级只经 `upgrade_store` 进行；递增 `codec::VERSION` 时，须在 `REGISTRY` 登记转换或经维护者批准的硬切，并运行 `generate_current_version_fixture` 为新版本生成夹具；登记表中有转换时，`lattice-system-harness` 的 `fast_daemon_install` 还要覆盖用真实二进制完成升级的场景，见[格式升级](../../docs/architecture/storage.md#格式升级)。
- 已使用会话的树只追加节点，每次推进以单个写事务改写末端未关闭的 Step，结论只由节点已保存的 `progress` 推导；`blobs` 与 `blob_meta` 为只追加图片表，`delete_draft` 与 `rewind` 不回收其条目；过期草稿会话由 `delete_draft` 在单写事务中复核资格并整体删除；查询保持纯只读，退回只移动会话当前节点指针，见[预留、progress 与结论](../../docs/architecture/session/README.md#预留progress-与结论)、[表、读取范围与 rewind](../../docs/architecture/session/README.md#表读取范围与-rewind)与[会话状态与草稿清理](../../docs/architecture/session/concurrency.md#会话状态与草稿清理)。
- 写事务内只做内存编码与提交，同步接口由异步调用方放入 blocking 线程执行；锁范围与提交失败后的停写重开见[事务与一致性](../../docs/architecture/session/concurrency.md#事务与一致性)与[锁与并发语义](../../docs/architecture/storage.md#锁与并发语义)。
- 调用槽位绑定（`InvocationBinding`、`BindingIdentity`）由本 crate 的 `store` 模块定义并维护，`tool_identity` 为不透明字符串；持久身份、规范 JSON 与参数摘要经 `lattice-conversation` 取得（[ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md#5-身份与规范-json-归-lattice-conversation)）。
- 轮次与槽位详情查询只依赖存储记录，`SlotDetail` 仅投影调用身份、槽位状态、结局、机器错误码与内容摘要元数据（排除参数、结果正文、错误消息原文、schema 与冻结秘密），见[调用槽位](../../docs/architecture/session/steps.md#调用槽位)。
- 本 crate 之外：对话消息、身份、规范 JSON、模型选择值与用量数据结构由 `lattice-conversation` 负责；模型上下文编辑、归约与投影由 `lattice-context` 负责；profile 发现与解析由 `lattice-profile` 负责；provider 请求、Turn 协调、工具执行接口与 CLI 分别由 `lattice-llm`、`lattice-server` 和 `lattice-cli` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-session` |
| 修改依赖或 `test-utils` 特性边界 | `cargo xtask harness-boundary` |
| 修改记录编码、会话树、事务或读取投影 | `cargo test -p lattice-server`、`cargo test -p lattice-cli`，并用当前构建的 `lattice` 二进制运行 `cargo test -p lattice-system-harness --test direct_tree_session` |
| 修改提交阶段或崩溃后结论推导 | 构建带 `--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 的 `lattice` 二进制并运行 `cargo test -p lattice-system-harness --features fake-tools,crash-barriers --test direct_crash_barriers` 验证真实提交窗口 |
| 修改格式查询、升级、转换登记或夹具 | `cargo test -p lattice-session`、`cargo test -p lattice-server`、`cargo test -p lattice-cli`，构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_daemon_install` |
