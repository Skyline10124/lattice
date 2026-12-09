# lattice-ipc 工作指引

本地 IPC 的线上协议：请求、响应、登录帧、错误与展示类型，版本魔数与单帧编解码，本机身份与目录权限核验，以及线上形状快照门禁，被 `lattice-local`、`lattice-server` 与 `lattice-daemon` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 唯一公开子模块 `ipc` 与根模块的显式重导出 |
| `src/drain_timeout.rs` | `--drain-timeout` 时长的解析，不进入线上格式 |
| `src/types.rs` | 请求、响应、视图、状态、IM 载荷与错误类型 |
| `src/models.rs` | 模型候选的查询与展示类型 |
| `src/auth.rs` | 凭据展示类型、登录 provider 校验与登录连接帧 |
| `src/ipc.rs` | 协议号与魔数、帧读写、版本无关控制帧、对端与目录核验 |
| `src/wire_shape/`、`src/wire_shape.json` | 线上形状快照门禁 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[工程规范](../../docs/development/engineering.md) |
| 分帧、魔数、超时、目录权限与对端 UID 核验 | [私有存储与持久化](../../docs/architecture/storage.md#本地访问与所有权边界)、[会话存储与并发](../../docs/architecture/session/concurrency.md#输入与传输限制) |
| 请求、响应、视图与分页常量 | [实现模块与公开操作](../../docs/architecture/session/operations.md)、[重开、取消与未完成状态](../../docs/architecture/session/recovery.md#观察与重连)、[IM 网关](../../docs/architecture/im.md) |
| 线上格式与协议号 | [线上形状快照门禁](../../docs/architecture/crates.md#线上形状快照门禁) |
| 模型候选与凭据展示类型 | [模型引用与元数据](../../docs/architecture/llm/models.md#模型候选)、[凭据、Sign in with ChatGPT 与 Vertex AI OAuth](../../docs/architecture/llm/credentials.md) |

## 约束

- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。
- 根模块保持显式重导出列表，不使用通配符，也不重导出会话库写入接口；只供测试复用的魔数与分帧辅助放在 `test-utils` 下。
- 携带秘密或用户输入的类型保持清零，且不实现暴露明文的 `Debug`。
- 诊断文案由后台生成后随帧下发，本层不重复维护文案。
- 本 crate 之外：客户端句柄、观察流与登录客户端由 `lattice-local` 负责；实例锁、socket 生命周期、错误映射、展示类型转换与后台协调由 `lattice-server` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-ipc` 与 `cargo clippy -p lattice-ipc --all-targets -- -D warnings` |
| 修改线上类型、字段属性或协议分帧 | `env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-ipc wire_shape` |
| 修改 `Cargo.toml` 依赖或 `test-utils` feature | `cargo xtask crate-boundary` 与 `cargo xtask harness-boundary` |
| 修改被后台或前端消费的类型与方法 | `cargo test -p lattice-local`、`cargo test -p lattice-server`、`cargo test -p lattice-cli -p lattice-tui` |
