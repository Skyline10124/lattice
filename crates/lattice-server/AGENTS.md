# lattice-server 工作指引

本地后台的协调中心：持有会话库与持久 Turn 执行，托管进程内组件，提供进程内服务门面与 IM 平台凭据存储，被 `lattice-daemon` 与 `lattice-im` 调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs`、`src/root.rs` | 根模块公开面与工作区规范路径解析 |
| `src/im_auth.rs` | IM 平台凭据文件 `im/auth.json` 的读写 |
| `src/session.rs` | 会话库的内部异步门面与 `SessionId` 解析 |
| `src/configure.rs`、`src/profile.rs`、`src/config_rejection.rs` | 会话设置计算、profile 加载与配置拒绝原因 |
| `src/stores.rs` | 共享会话库句柄、故障停写与重开、格式查询与升级 |
| `src/local/mod.rs`、`src/local/types.rs`、`src/local/ipc.rs` | 后台宿主入口、实例锁与 socket |
| `src/local/components.rs` | 进程内可选组件的挂载、重新挂载、存储升级与停机收尾 |
| `src/local/error.rs`、`src/local/presentation.rs` | 后台错误到 IPC 错误的映射，领域类型到 IPC 展示类型的转换 |
| `src/local/server.rs` | `serve`：连接处理、请求分发、视图推送与有界停机 |
| `src/local/service.rs` | 进程内服务门面 `Service` 与只读观察句柄 `InProcessTurn` |
| `src/local/auth.rs`、`src/local/auth/login.rs` | 凭据命令与 OAuth 登录交换 |
| `src/local/metadata.rs` | 模型元数据的刷新调度 |
| `src/turn/` | Turn 准入、执行、请求组装、重试、调用分发与 Step/Turn 关闭 |
| `src/turn/act.rs` | 按会话选用的 CXP 节点冻结工具目录，运行脚本并分发子调用 |
| `src/turn/tools.rs` | 工具执行接缝 `ToolExecutor` 与测试假执行器 |
| `src/turn/observer.rs` | 观察者的条目与文字推送 |
| `src/turn/crash_barrier.rs` | `test-crash-barriers` 下的提交后停点与调度插桩 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[会话与 Turn](../../docs/architecture/session/README.md)、[实现模块与公开操作](../../docs/architecture/session/operations.md)、[工程规范](../../docs/development/engineering.md) |
| IM 凭据存储、组件托管或进程内 `Service` 接口 | [IM 网关](../../docs/architecture/im.md)、[私有存储与持久化](../../docs/architecture/storage.md) |
| 提交准入、配置冻结、脱敏与重试预算 | [Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md)、[文本脱敏与诊断规整](../../docs/architecture/sanitization.md)、[会话设置](../../docs/architecture/session/settings.md) |
| Step 事务、调用槽位、锁与故障停写 | [Step 执行与结果保存](../../docs/architecture/session/steps.md)、[会话存储与并发](../../docs/architecture/session/concurrency.md)、[私有存储与持久化](../../docs/architecture/storage.md#锁与并发语义) |
| 找回、视图观察、取消、草稿清理与后台 `stop` | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[会话状态与草稿清理](../../docs/architecture/session/concurrency.md#会话状态与草稿清理) |
| 模型候选、展示转换、元数据调度与凭据交换 | [Crate 职责与依赖边界](../../docs/architecture/crates.md#类型归属与门面传递)、[模型接入](../../docs/architecture/llm/README.md)、[模型引用与元数据](../../docs/architecture/llm/models.md#元数据的来源与合并)、[凭据、Sign in with ChatGPT 与 Vertex AI OAuth](../../docs/architecture/llm/credentials.md) |
| 工具执行接缝、目录冻结与测试假工具 | [`act` 执行器](../../docs/architecture/cxp/executor.md)、[CXP 网关](../../docs/architecture/cxp/gateway.md)、[Step 执行与结果保存](../../docs/architecture/session/steps.md#调用槽位)、[Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#执行配置冻结)、[ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md)、[测试工程](../../docs/development/testing.md) |

## 约束

- 内部子模块全部私有，生产公开面只由根模块导出，不重导出其他 crate 的领域类型；只供测试使用的入口放在 `#[cfg(any(test, feature = "test-utils"))]` 下。
- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。系统调用经 `rustix` 完成；`libc` 只作为 `test-crash-barriers` 的可选依赖，用于只向调用线程发送 `SIGSTOP`。
- `TurnCoordinator` 是唯一的持久 Turn 协调者；阻塞式会话库访问放入 `spawn_blocking`，写事务内不等待模型、工具执行器或网络。
- 本地 IPC 与进程内调用共用 `local/service.rs` 的同一套操作实现；`serve` 是唯一的停机执行点。
- `ToolExecutor` 经构造参数注入，生产使用 `act` 执行器；接受事务前冻结本轮工具目录，模型请求与批次校验使用同一份目录。
- `im_auth.rs` 遇到权限或格式不符时返回类型化错误，不自动修复；凭据不出现在任何诊断里。
- `local/presentation.rs` 用穷尽 `match` 与完整结构体解构做逐字段转换，不经 JSON 往返。
- 本 crate 之外：客户端句柄与日志初始化由 `lattice-local` 负责；IPC 协议与线上类型由 `lattice-ipc` 负责；IM 协议与台账由 `lattice-im` 负责；文本脱敏由 `lattice-redact` 负责；profile 由 `lattice-profile` 负责；会话库表与事务原语由 `lattice-session` 负责；provider 协议与凭据生命周期由 `lattice-llm` 负责；终端与命令行呈现由 `lattice-tui` 与 `lattice-cli` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-server` 与 `cargo test -p lattice-server --features test-utils,test-fake-tools,test-crash-barriers` |
| 修改 `im_auth` 或进程内 `Service` 接口 | `cargo test -p lattice-im` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` |
| 修改 Turn 协调、流消费或工具接线 | `cargo test -p lattice-agent`、`cargo test -p lattice-session` |
| 联动修改 `lattice-ipc` 请求、响应、登录帧或展示类型 | `env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-ipc wire_shape` |
| 修改后台协议处理或展示转换 | `cargo test -p lattice-local`、`cargo test -p lattice-cli -p lattice-tui`，并按[测试工程](../../docs/development/testing.md)运行受影响的 `lattice-system-harness` 场景 |
