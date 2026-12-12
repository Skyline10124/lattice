# lattice-redact 工作指引

领域中立的文本脱敏与单行诊断规整原语：已知凭据替换、确定性形状规则与有界单行折叠，被 `lattice-llm`、`lattice-server` 与 `lattice-im` 调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开入口 `Redactor` 与策略类型 |
| `src/known.rs` | 已知凭据的单遍替换 |
| `src/shapes.rs` | 形状规则 |
| `src/normalize.rs` | 单行折叠与按字符边界截断 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [文本脱敏与诊断规整](../../docs/architecture/sanitization.md)、[Crate 职责与依赖边界](../../docs/architecture/crates.md)、[工程规范](../../docs/development/engineering.md) |
| 配置拒绝、LLM 或 IM 消费侧契约 | [配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因)、[凭据与 Sign in with ChatGPT](../../docs/architecture/llm/credentials.md)、[IM 网关](../../docs/architecture/im.md) |

## 约束

- 禁止 `unsafe`；生产依赖只有标准库与 `regex`，没有内部 crate 依赖，由 `cargo xtask crate-boundary` 检查。
- 处理顺序、规则集合与幂等要求以[文本脱敏与诊断规整](../../docs/architecture/sanitization.md)为准。
- `Redactor` 不在 `Debug` 中暴露已知凭据，也不提供读回凭据列表的方法。
- 本 crate 之外：命令行参数错误的防回显由 `lattice-cli` 负责；`reqwest::Error` 去掉 URL 由 HTTP 消费方负责；内存清零与屏蔽 `Debug` 由各凭据类型自行承担；`lattice-system-harness` 保留独立的证据脱敏实现。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-redact` 与 `cargo clippy -p lattice-redact --all-targets -- -D warnings` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` 与 `cargo tree -p lattice-redact --depth 1` |
| 修改形状规则、已知值门槛或截断行为 | `cargo test -p lattice-llm -p lattice-server -p lattice-im` |
