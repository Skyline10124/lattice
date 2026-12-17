# lattice-store 工作指引

Linux 私有存储原语：状态根布局、受保护路径核对、私有目录与文件的原子读写、文件锁、`fsync` 屏障与位置能力探测。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开接口的重导出 |
| `src/layout.rs` | 私有状态根解析与目录拓扑 |
| `src/protected.rs` | 受保护路径的属主、类型和写权限核对，普通文本限量读取与行号换算 |
| `src/private_file.rs` | 私有目录与文件的核验、读取与原子替换 |
| `src/durability.rs` | 文件与目录的 `fsync` |
| `src/lock.rs` | `flock` 操作锁与同进程排队的严格锁 |
| `src/probe.rs` | 位置能力探测 |
| `src/error.rs` | 存储与持久性错误 |
| `src/bin/lattice-store-probe.rs` | 能力探测命令行工具 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [私有存储与持久化](../../docs/architecture/storage.md)、[宿主平台](../../docs/architecture/platform.md)、[工程规范](../../docs/development/engineering.md) |
| 受保护路径 | [全局 agents 目录的权限](../../docs/architecture/session/acceptance.md#配置来源与后台启动)与[CXP 网关](../../docs/architecture/cxp/gateway.md) |
| 状态根布局 | [私有状态根](../../docs/architecture/storage.md#私有状态根) |
| 私有目录与单分量私有文件读写 | [凭据与 Sign in with ChatGPT](../../docs/architecture/llm/credentials.md#authjson)、[ADR 0011](../../docs/adr/0011-im-gateway-inside-backend.md) |
| 锁顺序与票号排队 | [锁与并发语义](../../docs/architecture/storage.md#锁与并发语义) |
| 位置探测与持久性屏障 | [首次创建](../../docs/architecture/storage.md#首次创建)、[能力探测](../../docs/architecture/storage.md#能力探测) |

## 约束

- 保持零工作区内部 crate 依赖。
- `lattice-profile` 与 `lattice-cxp-gateway` 共用 `protected` 的核对规则。调用方提供期望的属主和类型，负责文件格式与领域诊断。
- `layout` 只维护通用的状态根拓扑；会话库的文件名、锁文件名与表结构由 `lattice-session` 定义。
- `private_file` 是私有子模块，接口只处理目录句柄、单个路径分量与字节，不含 JSON 或业务语义；权限或属主不符时返回错误，不自动修复。
- `lattice-store-probe` 会建立临时目录与文件，只在明确指定的目标状态目录运行。
- 本 crate 之外：会话库与领域事务由 `lattice-session` 负责；模型凭据格式与校验由 `lattice-llm` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-store` 与 `cargo clippy -p lattice-store --all-targets -- -D warnings` |
| 修改 `Cargo.toml` 依赖 | `cargo tree -p lattice-store --edges normal`（确认无工作区内部 crate 依赖） |
| 修改受保护路径与读取 | `cargo test -p lattice-profile -p lattice-cxp-gateway` |
| 修改私有目录与文件原语 | `cargo test -p lattice-llm` |
| 修改布局、锁、屏障或探测 | `cargo test -p lattice-session`、`cargo test -p lattice-server` |
