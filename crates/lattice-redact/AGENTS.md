# lattice-redact 工作指引

提供领域中立的统一文本脱敏与单行诊断规整原语：已知凭据内置线性 Aho-Corasick 自动机单遍重叠区间并集替换、7 条确定性 JSON 安全形状规则与按 Unicode 字符边界的有界单行折叠，被 `lattice-llm`、`lattice-server` 与 `lattice-im` 调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 根模块公开入口：`REDACTED`、`KnownSecretPolicy`、`ShapePolicy`、`Redactor`（屏蔽秘密原文的 `Debug`），以及规整原语重导出 |
| `src/known.rs` | 已知凭据按策略过滤去重，以及基于稀疏有序边表、失败链 `max_len` 传播与单调栈的单遍重叠区间并集替换 |
| `src/shapes.rs` | 7 条按固定顺序执行的确定性形状规则（URL userinfo、认证方案与 API key 头、查询参数凭据、Telegram Bot 路径、JWT、已知前缀密钥与带 JSON 转义保护及请求 ID 标签豁免的不透明长混合串） |
| `src/normalize.rs` | 控制字符与空白单行折叠 `collapse_single_line`、Unicode 字符边界截断 `truncate_chars` 与组合入口 `bound_single_line` |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [文本脱敏与诊断规整](../../docs/architecture/sanitization.md)、[Crate 职责与依赖边界](../../docs/architecture/crates.md)、[工程规范](../../docs/development/engineering.md) |
| 配置拒绝、LLM 或 IM 消费侧契约 | [配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因)、[凭据与 Sign in with ChatGPT](../../docs/architecture/llm/credentials.md)、[IM 网关](../../docs/architecture/im.md) |

## 约束

- `#![forbid(unsafe_code)]`，`Cargo.toml` 生产依赖仅允许标准库与 `regex`（零内部 workspace 依赖，不引入 `reqwest`、`tokio` 或生产依赖 `serde`），由 `cargo xtask crate-boundary` 门禁检查。
- 严格执行“先已知值单遍重叠并集替换 → 再按序形状正则 → 最后按需单行折叠与截断”顺序；所有形状规则必须保持幂等、不吞噬 JSON 闭合引号与合法转义序列，并避免误杀文件路径、32 位 `SessionId`、UUID、纯字母长标识符、带 `; request_id=` / `(request ID: ` 标签的合法请求标识及自然语言中的 `token refresh` / `basic authentication` 等诊断短语。
- `Redactor` 不在 `Debug` 中暴露任何已知凭据，也不提供读回凭据列表的方法。
- 本 crate 之外：CLI 命令行参数解析错误采用固定文案防回显（`lattice-cli`）；`reqwest::Error::without_url()` 由 HTTP 消费方在交入文本前执行（`lattice-im`）；类型层内存清零与屏蔽 `Debug` 由各凭据/会话类型自行承担；`lattice-system-harness` 受零产品依赖门禁约束，保留独立测试证据脱敏实现。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-redact` 与 `cargo clippy -p lattice-redact --all-targets -- -D warnings` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` 与 `cargo tree -p lattice-redact --depth 1` |
| 修改形状规则、已知值门槛或截断行为 | `cargo test -p lattice-llm -p lattice-server -p lattice-im` |
