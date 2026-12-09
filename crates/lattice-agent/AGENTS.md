# lattice-agent 工作指引

驱动单次模型请求尝试：打开流、处理取消与 deadline、转发增量并给出尝试结果，被 `lattice-server` 的 Turn 协调层调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开类型的重导出 |
| `src/model_step.rs` | `ModelStepDriver`：组装请求、打开流、转发增量与映射尝试结果 |
| `src/testing.rs` | `test-utils` 下的确定性 `LlmClient` 测试替身 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#模型请求与执行预算)、[模型接入](../../docs/architecture/llm/README.md#组成与归属)、[工程规范](../../docs/development/engineering.md) |
| 流增量回调与观察交接 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md#观察与重连) |
| 验证范围选择 | [测试工程](../../docs/development/testing.md) |

## 约束

- 工作区依赖只有 `lattice-llm` 与 `lattice-conversation`，单次尝试的驱动独立于存储与工具运行时。
- `ModelStepRequest::chat_request` 是模型请求的唯一构造入口。
- 结果区分请求未打开与流中终止。
- 显示增量与完整回复同源；调用方先追加增量再唤醒观察者。
- 本 crate 之外：provider 协议由 `lattice-llm` 负责；持久会话记录由 `lattice-session` 负责；模型循环、重试预算、调用分发与 Step/Turn 关闭由 `lattice-server` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-agent` |
| 修改流接口、取消/deadline 或 `src/testing.rs` | `cargo test -p lattice-agent --features test-utils` |
| 修改请求组装或 `ModelStepAttempt` 结果语义 | `cargo test -p lattice-server`，并用当前构建的 `lattice` 二进制运行 `cargo test -p lattice-system-harness --test direct_failures` |
