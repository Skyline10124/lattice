# lattice-im 工作指引

进程内 IM 网关库，由 `lattice-daemon` 经 `lattice-server` 的组件管理器托管；当前平台为 Telegram 私聊，接入文本、图片、贴纸与相册，经进程内 `Service` 提交并回复。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | 根模块的最小公开面 |
| `src/config.rs` | 只读读取 `im/config.toml` 与平台凭据，构造网关 |
| `src/identity.rs` | 平台前缀身份键与来源渠道 |
| `src/ledger/` | 私有台账的读写、相位校验、窗口清理、格式查询与升级 |
| `src/album.rs` | 按对话收集与闭合相册 |
| `src/media.rs` | 图片静态快筛、受控下载与文件头核验 |
| `src/command.rs` | 私聊白名单、内置命令与拒绝引导文案 |
| `src/usage.rs` | `/usage` 摘要 |
| `src/redact.rs` | 平台凭据脱敏 |
| `src/telegram.rs` | Telegram 更新解析、确认游标与平台接口 `TelegramIo` |
| `src/telegram_http.rs` | Telegram Bot API 的 HTTP 客户端 |
| `src/markdown.rs` | Markdown 到 Telegram 富消息 HTML 的投影与切分 |
| `src/reply.rs` | 流式草稿、`typing` 反馈与最终回复的发送 |
| `src/gateway.rs` | 网关初始化、主循环、恢复与子任务收尾 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [IM 网关](../../docs/architecture/im.md)、[Crate 职责与依赖边界](../../docs/architecture/crates.md)、[工程规范](../../docs/development/engineering.md) |
| 图片与相册输入、受控下载或拒绝引导 | [ADR 0013 第 8 节](../../docs/adr/0013-user-image-input.md#8-im-网关telegram-私聊图片与相册输入)、[对话模型与跨 Provider 投影](../../docs/architecture/session/conversation.md) |
| 台账、私有文件权限或状态路径 | [私有存储与持久化](../../docs/architecture/storage.md) |
| 凭据脱敏 | [文本脱敏与诊断规整](../../docs/architecture/sanitization.md) |
| 会话绑定、提交准入、取消与找回 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[实现模块与公开操作](../../docs/architecture/session/operations.md) |
| `/usage` 计数、缓存命中率与费用展示 | [用量、缓存与费用](../../docs/architecture/llm/usage.md)、[TUI 布局](../../docs/architecture/tui/layout.md#statusline) |

## 约束

- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)：只有 `lattice-daemon` 可以依赖本 crate，由 `cargo xtask crate-boundary` 检查。
- 构造阶段只读本地配置与凭据，不启动任务、不访问网络，也不触碰上一代实例正在使用的台账。
- 新话题按 [IM 网关](../../docs/architecture/im.md)传递可选的 CXP 节点名单，名字由后台校验。
- 本包唯一的 trait 是平台接口 `TelegramIo`，用作测试替身；时钟、存储与后台服务直接使用具体实现。
- Telegram 把机器人凭据放在请求 URL 中：`reqwest::Error` 先去掉 URL，再经 `ImRedactor` 脱敏，才能进入日志、诊断或回复。
- 台账只保存身份、相位、绑定与私聊时区偏好；凭据、消息与回复正文、图片字节、轮询游标与草稿编号留在台账之外。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-im` 与 `cargo clippy -p lattice-im --all-targets -- -D warnings` |
| 修改依赖或公开导出 | `cargo xtask crate-boundary` 与 `cargo xtask harness-boundary` |
| 修改文档或工作指引 | `cargo xtask docs-check` |
