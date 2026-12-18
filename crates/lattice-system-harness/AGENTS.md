# lattice-system-harness 工作指引

驱动已构建的 `lattice` 与 `lattice-daemon` 二进制执行全系统黑盒场景，并提供本地 `tui_mock` 调试环境，被开发验收、`xtask ci`、`xtask rollout` 与 `xtask tui-mock` 使用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开驱动接口的重导出 |
| `src/world.rs`、`src/daemon.rs` | 场景隔离环境与场景自有后台的启动、重启、停止和清理 |
| `src/driver.rs`、`src/cli.rs` | 被测二进制核验、独立进程组的命令执行与结果采集 |
| `src/scenario.rs` | 场景分层与时长预算 |
| `src/fake_llm.rs`、`src/provider.rs`、`src/tls.rs` | 假 provider 服务、可控请求门与临时 CA |
| `src/session_send.rs` | `session send` 的 JSONL 解析与退出码核验 |
| `src/pty_tui.rs` | 真实 PTY 下的 TUI 驱动 |
| `src/artifacts.rs`、`src/assert.rs` | 失败产物、秘密脱敏与失败报告 |
| `src/tui_mock.rs`、`src/bin/tui_mock.rs` | 人工调试用的真实 TUI 环境 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [测试工程](../../docs/development/testing.md)、[宿主平台](../../docs/architecture/platform.md)、[工程规范](../../docs/development/engineering.md) |
| 被测二进制准备与运行命令 | [构建与运行](../../docs/development/testing.md#构建与运行) |
| 新增或修改产品场景 | [测试层](../../docs/development/testing.md#测试层)：场景意图写在测试文件的模块文档与测试名里 |
| 具体场景断言（会话、模型、IM、TUI、工具） | 对应领域的架构合同（如[会话与 Turn](../../docs/architecture/session/README.md)、[模型接入](../../docs/architecture/llm/README.md)、[IM 网关](../../docs/architecture/im.md)、[Dock 与输入区](../../docs/architecture/tui/dock.md#选择面板)、[移除旧 LANCET 执行器 ADR](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md)） |

## 约束

- 保持零 `lattice-*` 产品 crate 依赖，只经公开 CLI、JSONL、Local IPC 与 PTY 驱动产品，由 `cargo xtask harness-boundary` 检查。
- 隔离、预算、后台管理、清理与证据按[测试工程](../../docs/development/testing.md)执行；运行环境异常（含 PTY 环境错误）计为测试失败。
- 表示“变量不存在”时调用 `unset_env` 移除变量，空字符串表示变量已定义。
- `src/` 只放跨场景通用驱动；Direct 场景的共用辅助放在 `tests/support/mod.rs`；场景专用夹具与断言留在对应测试文件或同名目录中。
- [`act` 执行器](../../docs/architecture/cxp/executor.md)场景用真实 `lattice-act` 与 `tests/direct_cxp/` 下的假 CXP 节点。
- 需要假执行器的场景以 `#[cfg(feature = "fake-tools")]` 标记，并在启动后台前设置 `LATTICE_TEST_TOOLS`。
- 本 crate 之外：未公开的表编码、值版本与内部状态机分支由对应产品 crate 的测试负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 修改 `src/` 通用驱动或解析器 | `cargo test -p lattice-system-harness --lib` 与 `cargo xtask harness-boundary` |
| 修改 `fast_*` 场景 | 按[构建被测产物](../../docs/development/testing.md#构建被测产物)准备二进制，再运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_<场景>` |
| 修改 `direct_*` 场景 | 按[构建被测产物](../../docs/development/testing.md#构建被测产物)准备无测试 feature 的二进制，再运行 `cargo test -p lattice-system-harness --test direct_<场景>` |
| 修改假工具循环场景或 `tui_mock` 工具分支 | 先构建 `lattice` 与带 `--features lattice-server/test-fake-tools` 的 `lattice-daemon`，再运行 `cargo test -p lattice-system-harness --features fake-tools --test <场景>` |
| 修改 TUI 冒烟驱动或 `pty_tui_smoke` | `cargo test -p lattice-system-harness --test pty_tui_smoke`；含假工具的全集改用带 `lattice-server/test-fake-tools` 的 `lattice-daemon` 并加 `--features fake-tools` |
| 修改崩溃窗口场景 | 先构建带 `--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 的 `lattice-daemon`，再运行 `cargo test -p lattice-system-harness --features fake-tools,crash-barriers --test direct_crash_barriers` |
