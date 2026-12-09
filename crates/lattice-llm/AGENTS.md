# lattice-llm 工作指引

对外唯一的模型请求网关：五种协议适配器、provider 注册表、模型元数据、凭据、Sign in with ChatGPT 与 Vertex AI OAuth，被 `lattice-agent`、`lattice-server` 与 `xtask` 调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 公开接口的重导出 |
| `src/image_source.rs` | 请求编码时读取图片字节的接缝 |
| `src/gateway.rs`、`src/gateway/` | 请求网关：准入、按次解析配置与凭据、发送前预检与费用估算 |
| `src/availability.rs` | provider 与模型的可用性判定与补救提示 |
| `src/protocol/` | 五种协议适配器、请求编码、features、用量换算与消息投影 |
| `src/provider/` | 内置 provider 表与 `providers.toml` 解析 |
| `src/metadata/`、`src/models.rs`、`src/reasoning.rs` | 模型元数据、候选查询与推理档位 |
| `src/auth/` | `auth.json`、凭据脱敏器、Sign in with ChatGPT 与 Vertex AI OAuth |
| `src/tls.rs`、`src/client.rs`、`src/transport.rs`、`src/sse.rs`、`src/types.rs` | TLS 根、HTTP 客户端、传输错误与重发、SSE 解析与请求类型 |
| `src/reply.rs`、`src/reply_stream.rs` | 回复累积与流包装 |
| `src/stub.rs`、`src/testing.rs` | 测试用客户端与流辅助 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [模型接入](../../docs/architecture/llm/README.md)、[工程规范](../../docs/development/engineering.md) |
| 协议适配器、消息投影与 features | [协议适配器与 features](../../docs/architecture/llm/protocols.md)、[对话数据与模型投影](../../docs/architecture/session/conversation.md)、[Step 执行与结果保存](../../docs/architecture/session/steps.md#调用槽位) |
| 发送前预检、请求大小与回放 | [发送前检查与大小限制](../../docs/architecture/llm/protocols.md#发送前检查与大小限制)、[回放来源](../../docs/architecture/llm/protocols.md#回放来源) |
| provider 注册表、URL 与 HTTP 传输 | [provider 配置](../../docs/architecture/llm/providers.md)、[会话存储与并发](../../docs/architecture/session/concurrency.md#输入与传输限制)、[Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#模型请求与执行预算) |
| 模型元数据、可用性、推理档位与计费 | [模型引用与元数据](../../docs/architecture/llm/models.md)、[推理档位](../../docs/architecture/llm/reasoning.md)、[用量、缓存与费用](../../docs/architecture/llm/usage.md) |
| `auth.json` 与 OAuth 登录 | [凭据、Sign in with ChatGPT 与 Vertex AI OAuth](../../docs/architecture/llm/credentials.md)、[文本脱敏与诊断规整](../../docs/architecture/sanitization.md)、[重开、取消与未完成状态](../../docs/architecture/session/recovery.md#停止后台) |
| 工具 wire 名称与验证分层 | [ADR 0009](../../docs/adr/0009-remove-legacy-lancet-tool-executor.md)、[测试工程](../../docs/development/testing.md) |

## 约束

- 调用方只传入 `ProviderId`、`ModelId`、推理档位与类型化请求内容；endpoint、凭据与协议 features 由网关封装，见[组成与归属](../../docs/architecture/llm/README.md#组成与归属)。
- 适配器按 wire 协议划分，厂商差异只用该协议的 features 表达，模块内不硬编码厂商名；新增 feature 先修订[协议适配器与 features](../../docs/architecture/llm/protocols.md#features)。
- 请求构造与发送前预检走同一个入口，实时增量与完整回复由同一个累积器产生。
- 凭据只经 `auth/` 读写；新增凭据类型时同步纳入已知凭据的脱敏提取。
- HTTP 客户端关闭自动重定向，连接地址经 `net-guard` 校验后固定；修订请求头前先更新[输入与传输限制](../../docs/architecture/session/concurrency.md#输入与传输限制)。
- 本 crate 之外：私有目录与文件原语由 `lattice-store` 负责；文本脱敏由 `lattice-redact` 负责；日志初始化由 `lattice-local` 负责；URL、IP 与 DNS 分类由 `net-guard` 负责；持久对话类型由 `lattice-conversation` 负责；元数据刷新调度、模型循环与重试预算由 `lattice-server` 负责；会话树与 profile 分别由 `lattice-session` 与 `lattice-profile` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-llm` |
| 修改 `Availability::diagnostic` 或可用性变体 | `cargo test -p lattice-server -p lattice-cli`、`env -u LATTICE_UPDATE_WIRE_SHAPE cargo test -p lattice-ipc wire_shape` |
| 新增或修改协议适配器、`features` | `cargo test -p lattice-llm`、`cargo test -p lattice-agent`、`cargo test -p lattice-server` |
