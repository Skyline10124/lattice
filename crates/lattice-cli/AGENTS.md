# lattice-cli 工作指引

`lattice` 前端二进制：命令行解析、文本与 JSONL 渲染及退出码；连接后台与交互界面经 `lattice-local` 与 `lattice-tui` 完成，后台由独立的 `lattice-daemon` 承担。

## 模块

| 模块 | 负责 |
| --- | --- |
| `build.rs` | 构建期生成版本号与构建身份 |
| `src/main.rs` | 入口、`clap` 命令定义、runtime 与日志初始化 |
| `src/help.rs` | 全命令树的中文帮助、`--json` 策略与参数错误格式化 |
| `src/commands/mod.rs` | 子命令导出与会话库诊断的公用渲染 |
| `src/commands/run.rs` | `run`、`session send` 与 `session trigger` 的提交、观察、取消与输出 |
| `src/commands/session.rs` | 其余 `session` 子命令 |
| `src/commands/daemon.rs`、`src/commands/daemon/install.rs` | `daemon` 子命令组与用户级服务安装 |
| `src/commands/daemon/store_upgrade.rs` | 会话库与 IM 台账的格式查询、确认与升级报告 |
| `src/commands/im.rs` | `im` 子命令组 |
| `src/commands/secret_input.rs` | 无回显终端与标准输入的秘密读取 |
| `src/commands/auth.rs`、`src/commands/auth/` | `auth` 子命令与 ChatGPT / Vertex AI OAuth 登录交互 |
| `src/commands/models.rs` | `models` 子命令 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[会话与 Turn](../../docs/architecture/session/README.md)、[实现模块与公开操作](../../docs/architecture/session/operations.md#实现模块与公开操作)、[工程规范](../../docs/development/engineering.md) |
| 提交、配置拒绝与会话设置 | [Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#请求接受)、[配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因)、[会话设置](../../docs/architecture/session/settings.md#会话设置) |
| 找回、重连、取消与后台托管 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[本地后台与访问边界](../../docs/architecture/storage.md#本地后台与访问边界)、[宿主平台](../../docs/architecture/platform.md)、[ADR 0011](../../docs/adr/0011-im-gateway-inside-backend.md) |
| 输出记录与退出码 | [实现模块与公开操作](../../docs/architecture/session/operations.md#实现模块与公开操作)、[退出码](../../docs/architecture/session/operations.md#退出码) |
| `im` 子命令组与组件状态展示 | [IM 网关](../../docs/architecture/im.md) |
| `auth` 与 `models` 子命令 | [凭据、Sign in with ChatGPT 与 Vertex AI OAuth](../../docs/architecture/llm/credentials.md#凭据命令)、[模型引用与元数据](../../docs/architecture/llm/models.md#模型候选)、[provider 配置](../../docs/architecture/llm/providers.md#endpoint-的来源) |
| `tui` 分派 | [TUI 交互与视觉](../../docs/architecture/tui/README.md#组件接线) |
| 场景运行与验收步骤 | [测试工程](../../docs/development/testing.md) |

## 约束

- 依赖边界见 [Crate 职责与依赖边界](../../docs/architecture/crates.md)，由 `cargo xtask crate-boundary` 检查。
- 前端连接已经运行的后台，不自动启动后台。
- 工作区路径原样发送 `current_dir()`，规范化与校验交给后台。
- API key 与 IM 机器人凭据只从无回显终端或标准输入读取，不出现在命令行参数、日志、错误与标准输出中，见[凭据命令](../../docs/architecture/llm/credentials.md#凭据命令)。
- `--nodes` 只拆分名单，空字符串清空名单，名字校验由后台负责。
- `--model` 与 `--effort` 在前端只校验语法，取值是否可用由后台判定。
- 本 crate 之外：全屏交互界面由 `lattice-tui` 负责；客户端连接、观察与日志初始化由 `lattice-local` 负责；IPC 分帧与线上类型由 `lattice-ipc` 负责；配置、凭据与持久 Turn 执行由后台负责；全系统黑盒验收由 `lattice-system-harness` 负责。

### 帮助与参数错误

- 统一入口：全命令树的帮助模板、用法行、`--json` 策略、全局选项排序与参数错误格式化统一在 `src/help.rs` 维护；新增或修改子命令或选项时须同步更新 `usage_for_path`、`json_support_for_path` 与 `help_hint_for_args`。
- 单版精简中文：所有 `--help` 与 `-h` 输出保持一致且全中文，不写单独长帮助、不生成 `help` 子命令、不暴露 clap 默认英文段落或 `[default:]` / `[possible values:]` 尾注；描述简洁直接、少用括号、条目末尾不加 `。`，不在通用帮助中写死临时性实现限制（如特定 provider）。
- 占位符与术语：`value_name` 使用无空格简短中文占位符（如 `<会话ID>`、`<路径>`、`<节点号>`），仅命令/选项名与协议或领域术语保持原文（`Agent`、`provider`、`UUID`、`JSON`、`JSONL`、`systemd`、`cli`）；特定口径按对应架构合同表述（如 `session usage` 注明“等量 API 费用”且“未知项显示 -”）。
- `--json` 与全局选项：全局选项固定沉底（`-j`、`-v`、`-h`、`-V`）；`--json` 按命令区分 JSON / JSONL 说明；不支持 `--json` 的命令（`tui`、`daemon install` / `start` / `restart`）在帮助中隐藏 `-j, --json` 并在解析阶段以退出码 `2` 拒绝。
- 错误脱敏：所有参数解析错误经 `help::cli_error_message` 输出中文并指向最深层已知子命令的 `--help`（文本写 `stderr` 带 `错误：` 前缀，`--json` 写 `stdout` 结构化 `bad_request`，退出码 `2`），严禁回显原始输入或秘密。

## 验证

| 改动 | 运行 |
| --- | --- |
| 任何改动 | `cargo test -p lattice-cli` |
| 修改子命令、参数冲突或公开帮助面 | `cargo test -p lattice-cli`，构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_cli_help` |
| 修改 `daemon` 子命令组、`daemon install` 或 `im` 子命令组 | `cargo test -p lattice-cli`，构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_cli_help --test fast_daemon_install --test fast_im_cli` |
| 修改环境与配置来源隔离 | 构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_env_boundary` |
| 修改 Turn 流式渲染或交互流程 | `cargo test -p lattice-local`、`cargo test -p lattice-server`，并按影响运行对应的 `lattice-system-harness` 场景 |
