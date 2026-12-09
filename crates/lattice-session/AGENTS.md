# lattice-session 工作指引

全局会话库 `lattice.redb`：会话树的领域事务、由持久进度推导的结论、历史与轮次查询、格式升级，以及共享的领域字段类型，被 `lattice-profile`、`lattice-server` 与 `lattice-cli` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开接口的重导出 |
| `src/model/` | 独立于存储机制的领域字段类型与构造校验 |
| `src/store/mod.rs`、`src/store/types.rs` | `SessionStore`、执行锁、槽位详情与错误类型 |
| `src/store/input.rs` | 受检的单轮输入 |
| `src/store/binding.rs` | 调用槽位的绑定事实 |
| `src/store/codec.rs`、`src/store/open.rs`、`src/store/validate.rs` | 表与记录编解码、首次创建、严格打开与全库校验 |
| `src/store/write.rs`、`src/store/close.rs` | 领域写事务，以及由 `progress` 推导尝试、槽位、Step 与 Turn 结论 |
| `src/store/read.rs`、`src/store/local.rs` | 面向人类的历史读路径与面向模型请求的上下文读路径，图片字节的读时核验 |
| `src/store/settings.rs`、`src/store/config.rs`、`src/store/hex_digest.rs` | 会话设置、内容摘要配置表 |
| `src/store/upgrade.rs`、`src/store/migrations.rs` | 格式查询、转换登记表与升级 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [会话与 Turn](../../docs/architecture/session/README.md)、[私有存储与持久化](../../docs/architecture/storage.md#会话库)、[工程规范](../../docs/development/engineering.md) |
| 打开、校验与派生索引 | [身份、版本与打开](../../docs/architecture/storage.md#身份版本与打开)、[事务与一致性](../../docs/architecture/session/concurrency.md#事务与一致性) |
| Step 预留、调用槽位与关闭结论 | [Step 执行与结果保存](../../docs/architecture/session/steps.md)、[预留、progress 与结论](../../docs/architecture/session/README.md#预留progress-与结论)、[重开、取消与未完成状态](../../docs/architecture/session/recovery.md#执行者消失后的-turn) |
| 事务、锁、草稿删除与故障重开 | [会话存储与并发](../../docs/architecture/session/concurrency.md)、[锁与并发语义](../../docs/architecture/storage.md#锁与并发语义) |
| 格式查询、升级与转换登记 | [格式升级](../../docs/architecture/storage.md#格式升级)、[ADR 0015](../../docs/adr/0015-retain-sessions-across-store-format-upgrades.md) |
| 会话设置与用量查询 | [会话设置](../../docs/architecture/session/settings.md)、[当前路径的用量查询](../../docs/architecture/session/operations.md#当前路径的用量查询) |
| 存储演化背景与验证分层 | [ADR 0006](../../docs/adr/0006-tree-session-and-global-redb-store.md)、[ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md)、[测试工程](../../docs/development/testing.md) |

## 约束

- `SessionStore` 封装全部表与写事务，对外只提供窄领域接口；测试辅助放在 `#[cfg(test)]` 或 `test-utils` 下，生产路径全部经领域事务读写。
- 打开不转换格式，升级只经 `upgrade_store` 进行；递增格式版本时，须在 `REGISTRY` 登记转换或经维护者批准的硬切。
- 结论只由节点已保存的 `progress` 推导；派生索引随权威记录在同一写事务更新。
- 写事务内只做内存编码与提交；同步接口由异步调用方放入 blocking 线程执行。
- 本 crate 之外：对话、身份、规范 JSON 与用量数据结构由 `lattice-conversation` 负责；模型上下文的编辑、归约与投影由 `lattice-context` 负责；profile 由 `lattice-profile` 负责；provider 请求、Turn 协调与命令行分别由 `lattice-llm`、`lattice-server` 与 `lattice-cli` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-session` |
| 修改依赖或 `test-utils` 特性边界 | `cargo xtask harness-boundary` |
| 修改记录编码、会话树、事务或读取投影 | `cargo test -p lattice-server`、`cargo test -p lattice-cli`，并用当前构建的 `lattice` 二进制运行 `cargo test -p lattice-system-harness --test direct_tree_session` |
| 修改提交阶段或崩溃后结论推导 | 构建带 `--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 的 `lattice-daemon` 后运行 `cargo test -p lattice-system-harness --features fake-tools,crash-barriers --test direct_crash_barriers` |
| 修改格式查询、升级、转换登记或夹具 | `cargo test -p lattice-session`、`cargo test -p lattice-server`、`cargo test -p lattice-cli`，构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_daemon_install` |
