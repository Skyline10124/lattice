# lattice-local 工作指引

前端访问本地后台的唯一客户端门面：客户端句柄、会话观察与提交交接、OAuth 登录客户端、请求身份生成、提交前本地预检与 stderr 日志初始化，被 `lattice-cli` 与 `lattice-tui` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 扁平的显式重导出门面 |
| `src/image_file.rs` | 图片字节与文件的摘要核验与重读比对 |
| `src/display.rs` | CLI 与 TUI 共用的图片标记与会话库格式提示 |
| `src/endpoint.rs` | socket 端点、建连、对端核验与等待后台退场 |
| `src/client.rs` | `LocalClient` 的单次请求与查询，`LocalWatch` 的持续观察 |
| `src/operation.rs` | `LocalTurn`：提交或触发、取消、回执等待、找回与退出交接 |
| `src/login.rs` | OAuth 登录客户端 |
| `src/logging.rs` | 日志初始化，stdout 留给结构化输出 |
| `src/turn_plan.rs` | 提交、投喂与上下文操作前的本地预检 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[实现模块与公开操作](../../docs/architecture/session/operations.md)、[工程规范](../../docs/development/engineering.md) |
| 连接寻址、已运行后台连接与 `Departure` | [私有存储与持久化](../../docs/architecture/storage.md#本地后台与访问边界)、[停止后台](../../docs/architecture/session/recovery.md#停止后台) |
| `LocalWatch`、`LocalTurn`、取消交接与观察 idle | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[会话存储与并发](../../docs/architecture/session/concurrency.md#输入与传输限制) |
| `LocalAuthLogin`、`SensitiveLoginUrl` 与 IM 凭据/重载调用 | [凭据、Sign in with ChatGPT 与 Vertex AI OAuth](../../docs/architecture/llm/credentials.md#凭据命令)、[凭据命令与私有交换](../../docs/architecture/session/operations.md#凭据命令与私有交换)、[IM 网关](../../docs/architecture/im.md) |

## 约束

- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。
- 内部子模块全部私有，门面保持扁平的显式重导出列表，不使用通配符，也不暴露 IPC 帧与 `AuthKey`；只供测试复用的条目放在 `test` 或 `test-utils` 下。前端经 `LocalTurn` 观察会话。
- 只连接已经运行的后台，不自动启动后台。
- `SensitiveLoginUrl` 只能经 `expose` 读出，不实现 `Debug`、`Display`、`Serialize` 或隐式转换。
- 持续读取任务保留同一连接的半帧进度，界面轮询取消时不丢数据。
- 工作区路径原样转发，规范化与项目绑定校验由后台负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-local` 与 `cargo clippy -p lattice-local --all-targets -- -D warnings` |
| 修改 `Cargo.toml` 依赖或 `test-utils` feature | `cargo xtask crate-boundary` 与 `cargo xtask harness-boundary` |
| 修改客户端句柄、观察流、登录流或门面导出 | `cargo test -p lattice-cli -p lattice-tui`、`cargo test -p lattice-server` |
