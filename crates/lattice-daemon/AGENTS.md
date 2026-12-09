# lattice-daemon 工作指引

本地后台的独立宿主二进制 `lattice-daemon`：解析启动参数，初始化日志与运行时，监听停机信号，组装内置 IM 组件与配置目录监视，对接 systemd 通知，调用 `lattice_server::serve` 并映射进程退出码。

## 模块

| 模块 | 负责 |
| --- | --- |
| `build.rs` | 构建期生成版本号与构建身份 |
| `src/main.rs` | 参数解析、`--version`、运行时与信号、组件注册、退出码映射与实例锁的生命周期 |
| `src/im.rs`、`src/im_watch.rs` | 内置 IM 组件的组装、`~/.lattice/im` 目录准备与 `inotify` 配置监视 |
| `src/notify.rs` | systemd `$NOTIFY_SOCKET` 通知 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[工程规范](../../docs/development/engineering.md) |
| 启动参数、`$NOTIFY_SOCKET`、退出码与锁释放时序 | [实现模块与公开操作](../../docs/architecture/session/operations.md)、[退出码](../../docs/architecture/session/operations.md#退出码)、[重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[私有存储与持久化](../../docs/architecture/storage.md#本地后台与访问边界) |
| 内置 IM 组件组装与 `inotify` 目录监视 | [IM 网关](../../docs/architecture/im.md) |

## 约束

- 只提供二进制目标，不公开库或内部模块；后台业务、组件生命周期与存储协调在 `lattice-server`，IM 网关实现在 `lattice-im`。
- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。
- 不定义测试转发 feature；需要假工具或崩溃屏障时直接以 `--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 构建。
- 帮助与用户可见输出使用中文；系统调用经 `rustix`；私有配置目录的属主或权限不符时报告错误，不自动修复。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-daemon` 与 `cargo clippy -p lattice-daemon --all-targets -- -D warnings` |
| 修改参数、通知或退出码 | `TMPDIR=/tmp LATTICE_BIN=$PWD/target/debug/lattice LATTICE_DAEMON_BIN=$PWD/target/debug/lattice-daemon cargo test -p lattice-system-harness` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` 与 `cargo xtask harness-boundary` |
