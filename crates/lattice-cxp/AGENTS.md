# lattice-cxp 工作指引

本库为调用方与 CXP 节点提供同一份线格式，并为脚本管道提供消息定义。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 根模块显式重导出与公开子模块 `act` |
| `src/frame.rs` | 帧读写、分段解码与有界的紧凑 JSON 计长 |
| `src/decl.rs` | 操作、记录、技能索引条目与标识符检查 |
| `src/environment.rs` | 句柄、跨句柄的边与环境简述校验 |
| `src/digest.rs` | 目录摘要的计算与解析 |
| `src/receipt.rs` | 变更项校验、回执与摘要裁剪 |
| `src/message.rs` | 协议版本、请求、回复、结局与目录校验 |
| `src/node.rs` | 节点名与名单校验、保留名与套接字路径 |
| `src/act.rs` | 脚本管道的消息、读写入口、构建身份参数与内存超限退出码 |
| `src/wire_shape/`、`src/wire_shape.json` | 线上形状快照门禁 |

## 先读

- [上下文交换协议](../../docs/architecture/cxp/README.md)与[线格式和调用规则](../../docs/architecture/cxp/protocol.md)
- [Crate 职责与依赖边界](../../docs/architecture/crates.md)与[工程规范](../../docs/development/engineering.md)

## 约束

- 只依赖 `serde`、`serde_json` 和 `sha2`，让双方能独立使用协议库。
- 根模块逐项重导出协议类型和操作入口，只有 `act` 是公开子模块。管道复用帧编解码，版本边界见[线上形状快照门禁](../../docs/architecture/crates.md#线上形状快照门禁)。
- 有形状约束的类型由构造与解码共用校验入口，字段只读。[CXP 网关](../../docs/architecture/cxp/gateway.md)管理连接与调用，本库只处理协议值和帧。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-cxp` 与 `cargo clippy -p lattice-cxp --all-targets -- -D warnings` |
| 线上格式或版本 | `env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-cxp wire_shape` |
| 分段解码 | `cargo test -p lattice-cxp-gateway` |
| 节点名单 | `cargo test -p lattice-cxp-gateway` 与 `cargo test -p lattice-server configure` |
| 依赖 | `cargo xtask crate-boundary` 与 `cargo tree -p lattice-cxp --depth 1 -e normal` |
