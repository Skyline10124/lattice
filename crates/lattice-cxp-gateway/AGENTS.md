# lattice-cxp-gateway 工作指引

本库读取 CXP 默认节点名单，准备每轮的 CXP 挂载，执行操作并交回子调用结算。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开入口、开轮准备、目录冻结与路径重叠核对 |
| `src/config.rs` | 读取默认名单并定位配置错误 |
| `src/connection.rs` | 核对连接目标与对端，握手、编号与可中断的帧读取与整帧写出 |
| `src/call.rs` | 串行调用、取消、结算期限、重连与回执查询 |
| `src/settle.rs` | 核对回执与效果授权，转换为子调用结算 |
| `src/tests/` | 本地 CXP 节点夹具与网关测试 |

## 先读

- [`act` 执行器](../../docs/architecture/cxp/executor.md)、[CXP 网关](../../docs/architecture/cxp/gateway.md)与[线格式和调用规则](../../docs/architecture/cxp/protocol.md)
- [子调用记录](../../docs/architecture/session/steps.md#子调用记录)、[私有存储与持久化](../../docs/architecture/storage.md)与[Crate 职责与依赖边界](../../docs/architecture/crates.md)

## 约束

- 内部只依赖 `lattice-cxp`、`lattice-conversation` 和 `lattice-store`。协议值与形状校验归协议库，受保护路径核对归存储库。
- 每轮冻结实例和目录，重连只核对原实例，避免混用不同授权。写出开始后只对账，不重发操作。
- 取消轮询可打断读取，帧进度须随连接保存。回复、重连与对账共用一个结算期限。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-cxp-gateway` 与 `cargo clippy -p lattice-cxp-gateway --all-targets -- -D warnings` |
| 依赖 | `cargo xtask crate-boundary` |
