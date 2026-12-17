# lattice-profile 工作指引

单 Agent `agent.toml` 的发现、全局目录权限检查、严格解析、系统提示读取与默认模板生成，产出供 `lattice-server` 使用的 Agent 配置。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开类型、默认模板与加载入口的重导出 |
| `src/load.rs` | 唯一生产加载入口 `load_agent_profile`，调用 `lattice-store` 核对路径、读取文件并转换诊断 |
| `src/discovery.rs` | 项目与全局 `agents` 目录的定位 |
| `src/schema.rs` | 严格反序列化结构与公开的 `AgentProfile` |
| `src/defaults.rs` | 默认 `agent.toml` 模板 |
| `src/error.rs` | 带位置信息的 `ProfileError` |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [会话设置](../../docs/architecture/session/settings.md)、[Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#执行配置冻结)、[工程规范](../../docs/development/engineering.md) |
| 全局 `agents` 权限与系统提示路径 | [配置来源与后台启动](../../docs/architecture/session/acceptance.md#配置来源与后台启动) |
| 拒绝原因与诊断 | [配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因) |
| 禁止的顶层节 | [ADR 0009 第 6 节](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md#6-profile-删除-lancet-与-tools) |
| 字段数值与大小限制 | [输入与传输限制](../../docs/architecture/session/concurrency.md#输入与传输限制) |

## 约束

- 生产代码只经 `load_agent_profile` 加载，所有入口共享同一套安全边界。
- 解析拒绝未知字段与无效取值；字段在解析边界构造为领域类型，错误保留文件路径、节名、字段名与原始值或行号。
- 内部依赖只有 `lattice-conversation`、`lattice-session` 与 `lattice-store`。
- 本 crate 之外：会话配置与执行协调由 `lattice-server` 负责；会话设置持久化由 `lattice-session` 负责；命令行入口由 `lattice-cli` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-profile` |
| 路径核对或文件读取 | `cargo test -p lattice-store` |
| 修改公开 profile 类型或错误诊断 | `cargo test -p lattice-server` |
