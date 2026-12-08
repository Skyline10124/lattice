# lattice-cli 工作指引

维护 `lattice` 前端二进制入口、命令行解析、文本与 JSONL 渲染及退出码，客户端命令、日志初始化与交互界面全部经 `lattice-local` 与 `lattice-tui` 完成；本地后台守护进程由独立的 `lattice-daemon` 二进制承担。

## 模块

| 模块 | 负责 |
| --- | --- |
| `build.rs` | 引入共用 `crates/build_info.rs`，在构建期生成版本号与构建身份，归属规则见[类型归属与门面传递](../../docs/architecture/crates.md#类型归属与门面传递) |
| `src/main.rs` | `lattice` 前端入口、顶层 `--version` / `-V` 组合构建信息与 `lattice_local::current_protocol_version()`、显式多线程 Tokio runtime 构建、`clap` 命令定义、`args_request_json` 跳过带值选项参数位、`context-op` 有序编辑参数提取、`daemon install`/`start`/`restart`、`tui` 与 `im reload --upgrade-ledger` 拒绝 `--json` 及 `lattice_local::init_logging` 日志初始化 |
| `src/help.rs` | 全命令树统一中文帮助模板与用法行、按命令区分 `--json` 说明并隐藏不支持命令的 `--json`、全局选项沉底排序、命令行值解析器与全命令脱敏中文参数错误格式化 |
| `src/commands/mod.rs` | 子命令模块导出，以及人类可读会话库诊断的公用渲染（提示文字取自 `lattice_local::store_diagnostic_hint`） |
| `src/commands/run.rs` | 请求身份预生成与输出、`current_dir()` 读取与透传、经 `lattice-local` 的 `image_file_ref` / `read_verified_image` 读取图片与提交前本地预检（`check_turn_plan`）、`configure` 会话创建/设置更新、配置后图片重读核对、`run`/`session send` 与 `session trigger` 共用的 `LocalTurn` 提交/触发/观察/信号取消驱动、八种流式 JSONL 记录、按节点与尝试补齐停止正文并去重提示（见[会话操作](../../docs/architecture/session/operations.md)）与轮末人类摘要渲染及 `0`/`1`/`2` 退出码计算；`render_human_error` 在原始会话库诊断 JSON 后追加 `UnsupportedVersion` 提示，流式 `LocalUpdate::Error` 渲染保持原样 |
| `src/commands/session.rs` | `session` 子命令（`send`、`feed`、`context-op`、`trigger`、`inspect`、`rewind`、`list`、`log`、`turn`、`usage`、`cancel`）、复用的 `parse_node_id`（拒绝前导 `'+'`）与 `parse_channel`、本地计划预检（`check_feed_plan`、`check_context_op_plan` 与图片按 `sha256` 去重）、后台连接与调用，以及 `inspect` / 用量费用渲染与 `turn` 停止正文的 JSON 引用子行 |
| `src/commands/daemon.rs`、`src/commands/daemon/install.rs` | `lattice daemon` 子命令组分派、`daemon status`（渲染后台构建身份、IPC 协议号、支持的会话库格式与受托管组件运行状态）/ `daemon stop`（含同版本与跨版本控制帧/信号兜底的人类可读中文输出与 `--json` 状态输出）、`daemon start` / `daemon restart`（薄封装 `systemctl --user start|restart lattice.service` 及未安装 unit / 状态根占锁诊断），以及 `daemon install`（同目录有效用户可执行 `lattice-daemon` 核验、`TimeoutStopSec` 计算、`ExecStart` 可执行路径与后续参数分开转义、`lattice.service` 原子写入、`systemctl --user daemon-reload` / `enable` / `restart` 调用与启动失败时的对端进程号诊断）；这些 `systemctl` 入口先解析状态根，成功后核对状态根后台，只有协议一致的后台应答才算成功：后台仍较旧时写出双方协议号并指出实际运行的可执行文件，没有后台在监听时报出本前端的状态根；`restart` / `install` 成功但前后台构建身份不同时在 stderr 提示“协议兼容，但不是同一批构建”，该提示不改变退出码（`start` 不提示），比较规则见[实现模块与公开操作](../../docs/architecture/session/operations.md#实现模块与公开操作)；`restart` / `install` 支持 `--upgrade-store`，先刷新服务成功行与可选构建提示，再使用核验时的同一状态根调用 `store_upgrade`；`report_daemon_error` 的人类可读路径追加 `UnsupportedVersion` 提示 |
| `src/commands/daemon/store_upgrade.rs` | `restart` / `install` 与 `im reload --upgrade-ledger` 共用的会话库及 IM 台账格式查询、终端确认、单次升级、回执丢失后单次重查及中文报告；`restart` / `install` 按独立顺序分别推进会话库与 IM 台账（任一受阻不阻断另一存储，两者均成功才退出 `0`），`start` 不查询格式 |
| `src/commands/im.rs` | `lattice im` 子命令组分派（`reload [--upgrade-ledger]`、`auth set`、`auth remove`、`auth status`，支持 `--json` 且 `--upgrade-ledger` 与 `--json` 互斥、无回显终端或管道读取平台凭据及 `0`/`1`/`2` 退出码映射）；`report_im_error` 的人类可读路径追加 `UnsupportedVersion` 提示 |
| `src/commands/secret_input.rs` | `auth` 与 `im auth` 共用的无回显终端与标准输入单行秘密读取、16 KiB 上限、控制字符校验及信号下终端模式恢复 |
| `src/commands/auth.rs`、`src/commands/auth/` | `auth` 子命令、复用 `secret_input` 读取密钥、直接展示后台生成的 `ProviderAuthStatus.diagnostic`、SIWC 登录浏览器与粘贴交互（`login.rs`）及可唤醒输入线程（`login/input.rs`） |
| `src/commands/models.rs` | `models` 候选列表渲染、配置问题 stderr 提示与 `models refresh` |
| `tests/build_info.rs` | 独立集成测试目标，引入共用 `crates/build_info.rs` 运行构建期版本与身份推导测试；推导测试会启动 `git` 子进程，故与 `lattice` 二进制单测隔离进程 |

## 先读

| 修改的内容 | 读取 |
| --- | --- |
| 任何改动 | [Crate 职责与依赖边界](../../docs/architecture/crates.md)、[会话与 Turn](../../docs/architecture/session/README.md)、[实现模块与公开操作](../../docs/architecture/session/operations.md#实现模块与公开操作)、[工程规范](../../docs/development/engineering.md) |
| 提交、配置拒绝与会话设置 | [Turn 的接受与模型步骤](../../docs/architecture/session/acceptance.md#请求接受)、[配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因)、[会话设置](../../docs/architecture/session/settings.md#会话设置) |
| 找回、重连、取消与后台托管 | [重开、取消与未完成状态](../../docs/architecture/session/recovery.md)、[本地后台与访问边界](../../docs/architecture/storage.md#本地后台与访问边界)、[宿主平台](../../docs/architecture/platform.md)、[ADR 0011](../../docs/adr/0011-im-gateway-inside-backend.md) |
| `im` 子命令组与组件状态展示 | [IM 网关](../../docs/architecture/im.md) |
| `auth` 与 `models` 子命令 | [凭据与 Sign in with ChatGPT](../../docs/architecture/llm/credentials.md#凭据命令)、[模型引用与元数据](../../docs/architecture/llm/models.md#模型候选)、[provider 配置](../../docs/architecture/llm/providers.md#endpoint-的来源) |
| `tui` 分派 | [TUI 交互与视觉](../../docs/architecture/tui/README.md#组件接线) |
| 场景运行与验收步骤 | [测试工程](../../docs/development/testing.md)、[验证指南](../../docs/development/validation-guide.md) |

## 约束

- `Cargo.toml` 的内部直接依赖只允许 `lattice-local` 与 `lattice-tui`，普通依赖闭包中禁止出现 `lattice-server`、`lattice-llm`、`lattice-profile`、`lattice-agent`、`lattice-im`，由 `cargo xtask crate-boundary` 强制检查。前端不自动拉起后台：各命令连接已经运行的后台，未运行时返回中文 `not_running` 错误并以 `1` 退出；后台宿主与测试 feature 构建在 `lattice-daemon` 上完成，见[配置来源与后台启动](../../docs/architecture/session/acceptance.md#配置来源与后台启动)、[Crate 职责与依赖边界](../../docs/architecture/crates.md)与[测试工程](../../docs/development/testing.md)。
- 前端对工作区只读取 `std::env::current_dir()` 原样发送（`workspace_override` 原样透传），不在前端做 `canonicalize`；`current_dir()` 失败时在前端按 `Internal` 固定文案报错并以 `1` 退出，规范路径校验统一交由后台处理。
- API key 与 IM 机器人凭据只从无回显终端或标准输入读取，并在命令行解析错误处（含 `auth`、`im`、`im auth`）做脱敏拦截；SIWC 登录只输出授权 URL 与最终结果，使敏感材料隔离于命令行参数、日志、错误与标准输出，见[凭据命令](../../docs/architecture/llm/credentials.md#凭据命令)与 [IM 网关](../../docs/architecture/im.md)。
- `--model` 与 `--effort` 在前端只校验 `<provider>/<model>` 与档位名语法；提交前先生成并输出请求身份（新会话同时生成 `SessionId`），新建会话或显式传入 `--agent`、`--model`、`--effort` 时先调用 `configure` 再发出 `submit`，找回与历史读取统一走后台公开只读查询，见[会话设置](../../docs/architecture/session/settings.md#会话设置)与[请求身份与找回](../../docs/architecture/session/recovery.md#请求身份与找回)。
- 流式命令的 `--json` stdout 输出当前轮的 `configure`、`submit`、`cancel`、`head`、`entry`、`text`、`connection`、`error` 八种 JSONL 记录；人类可读模式在档位被自动调整时写一行提示并在轮末打印一次结局摘要，面向用户的等级等字段使用稳定的小写词，见[实现模块与公开操作](../../docs/architecture/session/operations.md#实现模块与公开操作)。
- CLI 消费 `LocalClient` 的观察 idle 诊断、`LocalTurn` 的回执等待结果与后台返回的已脱敏单行 `LocalError.message`，精确映射 `0`/`1`/`2` 退出码（`BadRequest`、`NotFound`、`Conflict` 以 `2` 退出），见[配置拒绝的原因](../../docs/architecture/session/acceptance.md#配置拒绝的原因)与[输入与传输限制](../../docs/architecture/session/concurrency.md#输入与传输限制)。
- 本 crate 之外：全屏交互界面由 `lattice-tui` 负责；客户端连接、观察状态机、回执交接与日志初始化由 `lattice-local` 负责；IPC 分帧与线上类型由 `lattice-ipc` 负责；profile、provider 配置、模型元数据与凭据的读取管理及持久 Turn 执行由 `lattice-server` 和 `lattice-llm` 负责；全系统黑盒与 release 验收由 `lattice-system-harness` 负责。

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
| 修改子命令、参数冲突或公开帮助面 | `cargo test -p lattice-cli`（常规标志类型由 `clap` 结构保证，单测锁定参数冲突与脱敏），构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_cli_help` |
| 修改 `daemon` 子命令组、`daemon install` 或 `im` 子命令组 | `cargo test -p lattice-cli`，构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_cli_help --test fast_daemon_install --test fast_im_cli`（使用假 `systemctl` 与临时 `XDG_CONFIG_HOME`，不触碰宿主真实 `systemctl`） |
| 修改流前拒绝、正文读取或退出码映射 | 在 `cargo test -p lattice-cli` 中同时核对 `pre-stream` 错误分类、正文读取失败与 `TurnOutcome` 的精确 `0`/`1`/`2` 退出码 |
| 修改环境与配置来源隔离 | 构建 `lattice` 与 `lattice-daemon` 后运行 `TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_env_boundary` |
| 修改 Turn 流式渲染或交互流程 | `cargo test -p lattice-local`、`cargo test -p lattice-server`，并按影响运行对应的 `lattice-system-harness` 场景 |
