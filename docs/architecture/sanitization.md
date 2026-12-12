---
status: active
---

# 文本脱敏与诊断规整

> 类型：架构合同
> 上位依据：[项目宪章](../governance/charter.md)、[工程规范](../development/engineering.md)

本合同是 LATTICE 文本脱敏与单行诊断规整规则的唯一出处，规定后台配置诊断（`lattice-server`）、模型接入与 SIWC、Vertex AI OAuth 的登录与刷新错误（`lattice-llm`）以及 IM 网关诊断（`lattice-im`）共用的脱敏引擎 [`lattice-redact`](../../crates/lattice-redact/src/lib.rs) 的执行顺序、策略档位与防误杀边界。

## 概念

| 概念 | 含义 | 状态持有者 | 生命周期 |
| --- | --- | --- | --- |
| 已知凭据替换 | 基于调用方提供的已知秘密列表执行单遍重叠区间并集替换，将全部重叠命中范围合并替换为固定占位符 `[REDACTED]` | 调用方凭据存储（`auth.json`、`im/auth.json`、SIWC 与 Vertex AI OAuth 的临时会话材料） | 按单次脱敏或实例生命周期编译为不可逆读的 `Redactor` |
| 形状规则兜底 | 按固定顺序执行的 7 条确定性正则规则，在已知列表之外遮蔽凭据位置、前缀密钥、JWT、Telegram Bot 路径与不透明长串 | 无状态（规则编译在 `lattice-redact` 中） | 进程内只读共享 |
| 诊断规整 | 将控制字符与连续空白折叠为单个空格，并按 Unicode 字符边界截断至调用方声明上限（超长附 `…`） | 无状态（规则在 `lattice-redact`） | 按条即时计算 |

## 组件与职责

| 组件 | 持有的状态 | 执行的规则 | 对外接口 |
| --- | --- | --- | --- |
| [`lattice-redact`](../../crates/lattice-redact/src/lib.rs) | 无持久状态；`Redactor` 持有已编译的已知凭据匹配器与 `ShapePolicy` | 严格按[执行流水线](#执行流水线)的顺序执行脱敏与规整；`Debug` 仅打印已知凭据条数与形状策略 | `REDACTED`、`KnownSecretPolicy`、`ShapePolicy`、`Redactor`（`new`、`redact`、`redact_single_line`、`redact_diagnostic`）、`collapse_single_line`、`truncate_chars`、`bound_single_line` |
| [`lattice-server`](../../crates/lattice-server/src/config_rejection.rs) | `ConfigRejection`，配置诊断的单一构造入口 | 从凭据存储借用 `auth.json` 的已知凭据，以 `KnownSecretPolicy::MinChars(8)`、`ShapePolicy::Full` 与 `1024` 字符上限生成脱敏单行配置/元数据/模型候选诊断 | crate 内部 `ConfigRejection` |
| [`lattice-llm`](../../crates/lattice-llm/src/auth/format.rs) | `auth.json` 凭据，以及 SIWC 与 Vertex AI OAuth 的临时会话材料 | 非 2xx HTTP 错误先解析原始 JSON 信封完成错误码与重试分类，再对展示字段以 `KnownSecretPolicy::AnyNonEmpty` + `ShapePolicy::Full` 脱敏（上限 `MAX_DIAGNOSTIC_CHARS = 256`）；流内错误、结束原因原值与 SIWC、Vertex AI OAuth 的登录与刷新错误采用同档策略；`provider` 与 `provider_request_id` 使用 `ShapePolicy::ExplicitOnly`；`bound_diagnostic` 只做单行折叠与截断，不脱敏 | crate 内部脱敏入口与公开 `bound_diagnostic`、`MAX_DIAGNOSTIC_CHARS` |
| [`lattice-im`](../../crates/lattice-im/src/redact.rs) | `ImRedactor`，以当前实例已知平台凭据构造 | `reqwest::Error` 先调用 `without_url()` 剥离含 `/bot<token>/...` 的请求路径，再以 `KnownSecretPolicy::AnyNonEmpty`、`ShapePolicy::Full` 与 `512` 字符上限生成单行诊断；后台的图片与请求体大小拒绝说明先脱敏为完整单行再识别，识别后只截断过长的可变部分，并附面向 IM 用户的操作引导 | 模块内 `ImRedactor` |

## 规则

### 执行流水线

```text
输入文本
  -> 1. 已知凭据单遍重叠区间并集替换
        - KnownSecretPolicy::AnyNonEmpty：替换全部非空已知凭据
        - KnownSecretPolicy::MinChars(n)：跳过 Unicode 字符数少于 n 的已知凭据
        - 严格重叠（含跨起点交叉重叠）的区间合并为单个 `[REDACTED]`；相邻不重叠的独立秘密各自替换；绝不二次重扫已产出的 `[REDACTED]`
  -> 2. 形状规则兜底（按 ShapePolicy）
        - ShapePolicy::None：跳过全部形状规则
        - ShapePolicy::ExplicitOnly：按序执行第 1–6 条显式规则
        - ShapePolicy::Full：按序执行全部 1–7 条规则
  -> 3. （按需）单行折叠与截断
        - collapse_single_line：控制字符（含换行、ESC、NUL）与连续空白折为单个空格并去首尾空白
        - truncate_chars：按 Unicode 字符数上限截断，超长保留 `max_chars - 1` 字符并附 `…`
```

严格先脱敏后截断，防止跨截断边界的秘密被截成半截而绕过匹配。

### 形状规则顺序与防误杀边界

规则基线参考 `rtb-redact` 并按 LATTICE 诊断与 JSON 错误信封解析要求修订；所有规则均不吞噬 JSON 与引号定界符，多次执行保持幂等；各规则的完整匹配条件见 [`shapes.rs`](../../crates/lattice-redact/src/shapes.rs)：

| 顺序 | 规则 | 匹配目标与替换结果 | 防误杀与边界说明 |
| --- | --- | --- | --- |
| 1 | URL userinfo | `scheme://user:pass@` → `scheme://[REDACTED]@` | 匹配不跨空白、`/`、`?`、`#` 与 JSON 的 `"`、`\`，userinfo 含单引号 `'` 等 RFC 3986 合法字符时照常覆盖，`https://host:443/v1` 与后续邮箱不被误判为 userinfo |
| 2 | 认证头与认证方案 | 显式头 `Authorization` / `Proxy-Authorization` 后的 `Bearer`/`Basic`/`Token` 值、`X-Api-Key:` / `X-Goog-Api-Key:` 头值，以及独立 `Bearer` 后的值（含 `.` 开头的值）无条件替换为 `[REDACTED]`；独立 `Basic` / `Token` 后的值去句尾 `.` 后仅在非空且含非小写字符或长度不少于 16 字节时替换 | 保留自然语言诊断（如 `token refresh failed`、`invalid token response`、`Token limit exceeded`、`Token expired.`、`Basic authentication required`） |
| 3 | 查询参数凭据 | 凭据类查询参数（`api_key`、`access_token`、`refresh_token`、`token`、`password`、`passwd`、`secret`、`signature`、`sig`、`auth`、`x_api_key`；名称大小写不敏感，词间分隔符可为 `_`、`-` 或省略）的值 → `[REDACTED]` | 值只在 `&`、空白、`#`、`"`、`\` 处结束，含 `;`、`,`、`(`、`)`、`'` 等 RFC 3986 sub-delims 的值完整覆盖，且不在 JSON 字符串中吞噬闭合 `"` 或转义 `\` |
| 4 | Telegram Bot 路径 | `/(file/)?bot<数字>:<长度不少于 20 的凭据片段>` → `/(file/)?bot[REDACTED]` | 即使旧 token 不在当前已知列表或路径未被提前剥离，仍兜底遮蔽，并兼容局部已知值替换收敛 |
| 5 | JWT | 三段式 `eyJ<10+>.eyJ<10+>.<10+>` → `[REDACTED]` | 覆盖 ChatGPT SIWC 的 OIDC `id_token` 与 JWT `access_token`，兼容局部已知值替换收敛 |
| 6 | 已知前缀密钥 | 带已知前缀（`sk-ant-`、`sk-`、`github_pat_`、`ghp_`、`gho_`、`ghs_`、`ghu_`、`glpat-`、`AIza`、`AKIA`、`ASIA`、`xox[baprs]-`）且总长不少于 20 字符的串 → `[REDACTED]` | 短于 20 字符的普通标识原样保留；兼容局部已知值替换收敛 |
| 7 | 不透明长混合串 | 连续 40 个以上、同时含 ASCII 字母与数字的 `[A-Za-z0-9_-]` 串 → `[REDACTED]` | 字符集不含 `/`、`+`、`=` 以保留文件路径；紧邻其前的合法 JSON 转义（`\b`/`\f`/`\n`/`\r`/`\t`/`\uXXXX`）保留，不破坏 JSON 语法；32 位 `SessionId`、36 位 UUID、纯字母长标识符（如 `subscription_sharing_usage_limit_exceeded`）、纯数字串，以及带 `; request_id=` / `(request ID: ` 标签且不超过 128 字符上限的合法请求标识保留；单独的 `provider_request_id` 使用 `ExplicitOnly` 跳过本条 |

本规则集不引入香农熵启发式检出，避免误杀合法高熵诊断标识（如哈希、UUID、模型版本号、长 `request_id`）并保持脱敏行为完全确定。形状识别属于尽力而为：既不在已知凭据集合中、又不命中上表任何形状的短秘密会原样显示。

## 保证

| 保证 | 适用范围 | 成立条件 |
| --- | --- | --- |
| 已知凭据重叠与占位符免疫 | 经 `Redactor` 处理的全部已知凭据 | 全部严格重叠区间（含跨起点交叉重叠）合并后一次替换，单遍输出且不重扫已生成的 `[REDACTED]` |
| 长重复凭据与长分段错误线性处理 | 含超长凭据、超长回调 URL 或超长分段错误正文的 `Redactor` | 已知凭据匹配树按模式总字节数线性建立；第 7 条的不透明串扫描与请求标识豁免判定随输入长度线性 |
| JSON 错误信封分类稳定与多次脱敏幂等 | provider HTTP/SSE 错误与跨层二次脱敏 | provider 错误先解析原始 JSON 信封完成分类再脱敏展示字段；全部形状规则不吞噬闭合 `"` 与合法 JSON 转义序列，并兼容已局部替换出的 `[REDACTED]` |
| 截断不泄露半截秘密 | `redact_diagnostic`（各调用点的字符上限见组件表） | 严格先脱敏、再单行折叠、最后按字符边界截断 |

## 范围之外

- **CLI 命令行参数解析错误**：[`lattice-cli`](../../crates/lattice-cli/src/help.rs) 采用固定中文文案与白名单校验消息，彻底不回显原始命令行参数，不走正则脱敏。
- **HTTP 请求 URL 提前剥离**：`lattice-redact` 不依赖 `reqwest`；Telegram 路径含凭据的 `reqwest::Error::without_url()` 由 [`lattice-im`](../../crates/lattice-im/src/redact.rs) 在交入 `Redactor` 前执行。
- **类型层防泄密与内存清零**：凭据类型的 `Zeroizing` 清零与屏蔽 `Debug`/`Display`，以及对话与会话记录类型不输出内容的 `Debug`，由各领域 crate 各自持有。
- **正常对话正文与工具结果**：模型回复、用户输入与工具结果正文不做自动脱敏。
- **黑盒测试失败证据脱敏**：[`lattice-system-harness`](../../crates/lattice-system-harness/src/artifacts.rs) 受零产品依赖门禁约束，保持独立实现，见[测试工程](../development/testing.md#脱敏与完整性)。
