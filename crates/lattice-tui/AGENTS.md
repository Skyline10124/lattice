# lattice-tui 工作指引

维护基于 `ratatui` 与 `crossterm` 的全屏终端界面，经 `lattice-local::LocalClient` 操作与观察当前会话，被 `lattice-cli` 的 `tui` 子命令调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | `TuiOptions` 与 `run` 入口，读取 `current_dir()`、经 `LocalClient::status` 连接已运行的本地后台并启动终端循环 |
| `src/app.rs` | 主事件循环，持有 `LocalTurn`、会话视图、在途 `configure` 请求并调度查询与重绘 |
| `src/session.rs` | 启动时经 `configure` 创建新会话或更新既有会话设置、按 `current_dir()` 原始字节核对只读打开会话的项目绑定并将对话条目按节点与调用身份转换为 `Block`，按尝试顺序插入停止正文、不完整说明与重试提示（见[持久对话与临时文字](../../docs/architecture/tui/README.md#持久对话与临时文字)） |
| `src/connection.rs` | 将回执、`configure` 回复、会话头、连接与查询异常、带 `ModelAttemptKey` 的 Info 级不完整说明、重试提示、Turn 结局及 `DetachReport` 转换为定级状态消息与退出文案，完成结局沿用 notice 等级，无 notice 时按 Info；后台错误带 `UnsupportedVersion` 诊断时，另起一行写出 `lattice_local::store_diagnostic_hint` 的提示 |
| `src/blocks.rs` | 扁平显示 `Block` 列表与按 `NodeId`、`InvocationId` 原位更新 |
| `src/input.rs` | 输入区缓冲、图片原子与路径粘贴识别、按键处理及 `<session_dir>/repl_history.txt` 纯文本历史读写 |
| `src/clipboard.rs` | `Ctrl+V` 经 `wl-paste` 或 `xclip` 有界读取剪贴板，以及剪贴板图片在 `/tmp` 下本进程私有目录的暂存 |
| `src/comment.rs` | 助手正文块级锚定与自包含 `<lattice-comment>` 消息编解码（含 `\r\n` 无损转义） |
| `src/drafts.rs` | 本地评论草稿缓冲（动态 `#1..=N` 局部编号）、原地编辑与被拒完整归还 |
| `src/probe.rs` | 启动时一次终端问答：OSC 11 背景色、kitty keyboard protocol 标志与 DA1，读到 DA1 应答为止 |
| `src/theme.rs` | 深色与浅色两套配色的取值表，以及按 `LATTICE_THEME`、OSC 11 应答与 `COLORFGBG` 选定配色 |
| `src/markdown.rs`、`src/wrapping.rs` | GFM 正文、代码块高亮、diff、表格解析及按显示宽度的统一折行 |
| `src/view.rs`、`src/view/` | 统一 `content_w` 布局、viewport 与浏览光标（`browse.rs`）、评论卡片（`comments.rs`）、选择面板与 Dock（`dock.rs`）及 `statusline.rs`；带 Warn 的 Completed 实时暂驻 Dock，释放后与历史结局使用 DimMeta，无 notice 的完成结局使用 ToolOk，见[状态消息与等级](../../docs/architecture/tui/README.md#状态消息与等级) |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[TUI 交互与视觉](../../docs/architecture/tui/README.md)、[工程规范](../../docs/development/engineering.md) |
| 布局尺寸与 statusline | [布局](../../docs/architecture/tui/layout.md) |
| 对话记录、Markdown 与工具行 | [对话记录与工具显示](../../docs/architecture/tui/transcript.md) |
| 输入区、状态栏模块与 `/model`、`/effort` 面板 | [Dock 与输入区](../../docs/architecture/tui/dock.md) |
| 浏览光标、评论与按键 | [浏览光标、评论与键盘](../../docs/architecture/tui/interaction.md) |
| 配色与色阶取值 | [配色与终端约定](../../docs/architecture/tui/palette.md)（实际用色规则）、[Cassette Futurism 配色资产](../../docs/reference/cassette-futurism-palette.md)（原始色值表） |
| 取消、退出交接与持久结局 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md#取消与退出)、[测试工程](../../docs/development/testing.md) |

## 约束

- `Cargo.toml` 的内部直接依赖只允许 `lattice-local`，普通依赖闭包中禁止出现 `lattice-server`、`lattice-llm`、`lattice-profile`、`lattice-agent`、`lattice-im`，由 `cargo xtask crate-boundary` 强制检查。
- 启动时新会话经 `configure(New)` 创建草稿会话，既有会话带 `--agent` 时经 `configure(Existing)` 更新设置，只读打开既有会话时按 `current_dir()` 的 Unix 原始字节与 `session.project_path` 比较（不在前端做 `canonicalize`），进入事件循环即开始 `watch`；Turn 运行中或有在途 `configure` 时输入区按 Enter 不提交普通消息，保留输入与评论草稿并在输入区标题线右端写出原因；提交前经 `check_turn_plan` 做本地预检（未通过时显示错误并保留输入与评论草稿），提交以固定 `trigger_channel = "tui"` 发出单通道或 `[tui/comment, tui]` 双通道原子 `TurnRequest`，同时携带最新已知设置的 `expected_settings`（含 `configure` 回执）与已同步确认视图位点的 `expected_position`（取 `self.head.position`，首条视图确认前取启动会话头的初始位点，在历史条目完成 `confirm_head` 前不随 `configure` 回执或待确认会话头提前变化），提交后不向 `BlockList` 插入乐观假块而在末尾纯派生提交等待提示，被配置拒绝、`SettingsChanged` 或 `PositionChanged` 冲突拒绝时展示说明并按规则归还输入与全部评论草稿（不再丢弃草稿；原锚点未在屏的草稿挂载在对话记录末尾、`SubmissionWait` 之前兜底显示并可编辑/删除），标题线按渠道渲染 `USER` / `USER · <channel>` 与 `CONTEXT · <channel>`（均带 `@<NodeId>`，其中合法 `tui/comment` 文本块原地渲染为只读评论卡片），向上翻页由 `SessionHead.has_older` 与 `LocalHistory.has_more` 显式驱动，见[启动、提交与运行](../../docs/architecture/tui/README.md#启动提交与运行)。
- `/model` 与 `/effort` 候选项取自后台模型候选查询，选定后异步发出 `configure(Existing)`，statusline 与 `/effort` 面板直接读取会话头，见[选择面板](../../docs/architecture/tui/dock.md#选择面板)。
- `connection.rs` 集中生成状态消息文案并决定等级，Dock 只按等级决定暂驻或常驻，组件间状态与句柄交接见[状态消息与等级](../../docs/architecture/tui/README.md#状态消息与等级)与[组件接线](../../docs/architecture/tui/README.md#组件接线)。
- raw 模式下直接从终端输入事件捕获 `Ctrl+C`，经当前 `LocalTurn` 按 `TurnId` 发出取消意图，退出交接、视图推送替换、向上翻页与断连恢复显示按[连接、结局与重载](../../docs/architecture/tui/README.md#连接结局与重载)与[取消、退出与恢复提示](../../docs/architecture/tui/README.md#取消退出与恢复提示)执行。
- `input.rs` 将已提交输入按纯文本行尽力写入 `<session_dir>/repl_history.txt`；所有布局统一以 `content_w` 和饱和整数运算计算几何尺寸，见[水平与垂直分配](../../docs/architecture/tui/layout.md#水平与垂直分配)。
- 界面运行态仅反映实时观察进度，调用终态以会话库节点持久记录为准（失败工具显示 `ToolError.message`）；新增工具卡片或交互元素以明确的数据契约与[功能边界](../../docs/architecture/tui/README.md#功能边界)为依据。
- 本 crate 之外：命令行参数解析与子命令分派由 `lattice-cli` 负责；客户端句柄与观察状态机由 `lattice-local` 负责；IPC 分帧由 `lattice-ipc` 负责；profile/provider/凭据读取与持久 Turn 执行由 `lattice-server` 和 `lattice-llm` 负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-tui` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` |
| 修改前后端接线、选择面板或取消流程 | 重新构建 `lattice-cli` 与 `lattice-daemon` 后运行 `cargo test -p lattice-system-harness --test pty_tui_smoke` |
| 修改 `TuiOptions` 或启动参数接口 | `cargo test -p lattice-cli` |
| 修改布局、配色、折行或交互体验 | 按[验证指南](../../docs/development/validation-guide.md)在真实终端中人工核验视觉与交互表现 |
