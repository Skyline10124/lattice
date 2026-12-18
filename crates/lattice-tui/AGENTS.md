# lattice-tui 工作指引

基于 `ratatui` 与 `crossterm` 的全屏终端界面，经 `lattice-local` 操作与观察当前会话，被 `lattice-cli` 的 `tui` 子命令调用。

## 模块

| 模块 | 负责 |
| --- | --- |
| `src/lib.rs` | `TuiOptions` 与 `run` 入口 |
| `src/app.rs` | 主事件循环 |
| `src/session.rs` | 启动时创建或打开会话，传递 Agent 与 CXP 节点名单，把对话条目转换为显示块 |
| `src/connection.rs` | 回执、会话头、异常与结局到状态消息的转换 |
| `src/blocks.rs` | 显示块列表与原位更新 |
| `src/input.rs` | 输入区、图片粘贴、按键与输入历史 |
| `src/clipboard.rs` | 剪贴板读取与图片暂存 |
| `src/comment.rs` | 评论的锚定与编解码 |
| `src/drafts.rs` | 本地评论草稿 |
| `src/probe.rs` | 启动时的终端能力问答 |
| `src/theme.rs` | 深浅两套配色与选定 |
| `src/markdown.rs`、`src/wrapping.rs` | Markdown 渲染、代码高亮与折行 |
| `src/view.rs`、`src/view/` | 布局、viewport、浏览光标、评论卡片、Dock 与 statusline |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[TUI 交互与视觉](../../docs/architecture/tui/README.md)、[工程规范](../../docs/development/engineering.md) |
| 启动、提交、连接与结局 | [启动、提交与运行](../../docs/architecture/tui/README.md#启动提交与运行)、[连接、结局与重载](../../docs/architecture/tui/README.md#连接结局与重载)、[状态消息与等级](../../docs/architecture/tui/README.md#状态消息与等级) |
| 布局尺寸与 statusline | [布局](../../docs/architecture/tui/layout.md) |
| 对话记录、Markdown 与工具行 | [对话记录与工具显示](../../docs/architecture/tui/transcript.md) |
| 输入区、状态栏模块与 `/model`、`/effort` 面板 | [Dock 与输入区](../../docs/architecture/tui/dock.md) |
| 浏览光标、评论与按键 | [浏览光标、评论与键盘](../../docs/architecture/tui/interaction.md) |
| 配色与色阶取值 | [配色与终端约定](../../docs/architecture/tui/palette.md)（实际用色规则）、[Cassette Futurism 配色资产](../../docs/reference/cassette-futurism-palette.md)（原始色值表） |
| 取消、退出交接与持久结局 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md#取消与退出)、[取消、退出与恢复提示](../../docs/architecture/tui/README.md#取消退出与恢复提示) |

## 约束

- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。
- `connection.rs` 集中生成状态消息文案并决定等级，Dock 只按等级决定显示方式。
- 界面运行态只反映实时观察进度，调用终态以会话库的持久记录为准。
- 布局统一以 `content_w` 和饱和整数运算计算几何尺寸。
- 新增工具卡片或交互元素以明确的数据契约与[功能边界](../../docs/architecture/tui/README.md#功能边界)为依据。
- 本 crate 之外：命令行解析由 `lattice-cli` 负责；客户端句柄与观察由 `lattice-local` 负责；IPC 分帧由 `lattice-ipc` 负责；配置、凭据与持久 Turn 执行由后台负责。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-tui` |
| 修改 `Cargo.toml` 依赖 | `cargo xtask crate-boundary` |
| 修改前后端接线、选择面板或取消流程 | 重新构建 `lattice-cli` 与 `lattice-daemon` 后运行 `cargo test -p lattice-system-harness --test pty_tui_smoke` |
| 修改 `TuiOptions` 或启动参数接口 | `cargo test -p lattice-cli` |
| 修改布局、配色、折行或交互体验 | 在真实的深色与浅色终端中人工核验视觉与交互表现，见[测试层](../../docs/development/testing.md#测试层) |
