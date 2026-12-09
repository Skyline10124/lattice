# net-guard 工作指引

领域中立的 URL 校验、DNS 解析、私有与保留地址分类及 DNS rebinding 域名检查，被 `lattice-llm` 调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | URL 校验、公网地址解析、地址分类与错误类型 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [宿主平台](../../docs/architecture/platform.md)、[工程规范](../../docs/development/engineering.md) |
| provider URL 与连接地址校验 | [provider 配置](../../docs/architecture/llm/providers.md#endpoint-的来源)、[会话存储与并发](../../docs/architecture/session/concurrency.md#输入与传输限制) |

## 约束

- 只依赖标准库与 `url`，输出同步纯函数，独立于异步运行时与上层协议。
- 连接前由调用方解析并固定已校验的公网地址，以在连接边界阻断 DNS rebinding；配置加载期的 URL 校验只是静态或尽力检查。
- 解析函数执行阻塞式名称解析，异步调用方把它放进 blocking 线程。
- 地址分类对齐 IANA 注册表。通用 provider 路径放行基准测试网段（如 `198.18.0.0/15`），以兼容本地代理的 fake-IP；工具出站对该网段一并拒绝，两条路径各自保持对应的隔离级别。
- 本 crate 之外：连接复用、重定向与传输策略由 `lattice-llm` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p net-guard` |
| 修改 `Cargo.toml` 依赖 | `cargo tree -p net-guard --depth 1`（核对仅含 `url`） |
| 修改公开签名或判定行为 | `cargo test -p lattice-llm` |
