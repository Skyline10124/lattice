---
status: active
---

# 后台与升级

| 项 | 内容 |
| --- | --- |
| 目标 | 安装并托管用户级后台服务、启停或重启后台、查询状态或跨版本停止更旧后台、在隔离环境中调试后台，处理升级差异与脚本字段 |
| 前提 | 部署宿主满足[平台要求](../../../architecture/platform.md)，`lattice` 与 `lattice-daemon` 安装在同一目录，前后台的 IPC 协议版本一致；跨协议版本升级可直接用新二进制重启或停旧后台；会话库或 IM 台账格式版本较旧时，由 `lattice daemon restart` 或 `install` 经确认后独立升级（IM 台账也可直接用 `lattice im reload --upgrade-ledger` 在不停机下原地升级） |
| 规则 | [宿主平台](../../../architecture/platform.md)、[ADR 0011](../../../adr/0011-im-gateway-inside-backend.md)、[停止后台](../../../architecture/session/recovery.md#停止后台)、[版本打开](../../../architecture/storage.md#身份版本与打开)、[格式升级](../../../architecture/storage.md#格式升级)、[ADR 0015](../../../adr/0015-retain-sessions-across-store-format-upgrades.md)、[测试工程](../../testing.md)、[用量费用](../../../architecture/llm/usage.md)、[关闭 Turn](../../../architecture/session/steps.md)、[模型候选](../../../architecture/llm/models.md#模型候选) |

## 命令

### 后台控制

```sh
# 写入（或更新）用户级 lattice.service 并启用与启动/重启后台（排空上限默认 60s）
lattice daemon install
lattice daemon install --drain-timeout 30s

# 通过薄封装或 systemctl 管理用户级服务与无人登录驻留
lattice daemon start
lattice daemon restart
systemctl --user status lattice
loginctl enable-linger

# 经本地 IPC 查询状态或排空停止后台（支持跨版本停止更旧后台；人类可读中文输出或 --json）
lattice daemon status
lattice --json daemon status
lattice daemon stop
lattice --json daemon stop
```

### 升级与输出字段适配

```sh
# 升级两个同目录二进制并重启用户级服务
cargo install --locked --path crates/lattice-cli
cargo install --locked --path crates/lattice-daemon

# 核对前后台构建身份、IPC 协议号与后台支持的会话库格式
lattice --version
lattice-daemon --version
lattice daemon restart
lattice daemon status

# 同步变更 unit 参数（例如 --drain-timeout），或将旧启动方式迁入 systemd 托管
lattice daemon stop
lattice daemon install
lattice --json daemon status

# 会话库或 IM 台账需要升级时，restart 与 install 按独立顺序分别显示升级计划：在终端中回答 y 才升级，默认不升级
lattice daemon restart
# 不在终端中运行（例如脚本）时，加上 --upgrade-store 跳过确认直接升级会话库与 IM 台账
lattice daemon restart --upgrade-store
# 仅原地升级旧版 IM 台账并立即重新挂载 IM（无需重启后台）
lattice im reload --upgrade-ledger

# 回退到旧二进制（以下以 v13 升至 v14 为例，副本版本取升级计划列出的原版本）：停止服务，用升级前的副本替换对应文件，装回旧版本的两个二进制后再启动服务
systemctl --user stop lattice
mv "${XDG_STATE_HOME:-$HOME/.local/state}/lattice/lattice.redb.v13.bak" "${XDG_STATE_HOME:-$HOME/.local/state}/lattice/lattice.redb"
# 若本次也升级了 IM 台账，同理移回台账副本
mv "${XDG_STATE_HOME:-$HOME/.local/state}/lattice/im/ledger.v1.bak" "${XDG_STATE_HOME:-$HOME/.local/state}/lattice/im/ledger"
systemctl --user start lattice
```

### 开发调试

按[宿主平台](../../../architecture/platform.md)的边界，直接启动入口用于开发调试与隔离测试。使用独立状态根，调试结束后停止并回收自有进程：

```sh
lattice-daemon --state-root /tmp/lattice-isolated-state --drain-timeout 30s
```

## 结果

### 后台控制

| 结果 | 含义与下一步 |
| --- | --- |
| `lattice daemon install` 退出 `0` | 已原子写入 `${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/lattice.service`（`TimeoutStopSec` 为排空上限加 30 秒），并依次完成 `systemctl --user daemon-reload`、按该文件绝对路径的 `systemctl --user enable` 与 `systemctl --user restart lattice.service`（已运行旧服务或更新排空时长时会优雅重启到最新配置；unit 不在运行中的 user manager 搜索路径里时，systemd 先将其链接进 manager 的配置目录），随后探测一次状态根，协议一致的后台已应答；构建身份与本前端不同时在 stderr 提示“协议兼容，但不是同一批构建”，仍退出 `0`；会话库不存在、已是当前格式或已经升级，会话库检查以 `1` 退出的情形见下方“升级与输出字段适配” |
| `lattice daemon install` 退出 `2` | 同目录缺失当前有效用户可执行的普通文件 `lattice-daemon`、传入了不支持的 `--json`、`--drain-timeout` 无效或加 30 秒后溢出，或可执行路径 / 状态根含无法写入 systemd unit 的字符，或状态根无法解析（`XDG_STATE_HOME` 与 `HOME` 均不可用）；未写 unit 且未调用 `systemctl` |
| `lattice daemon install` 退出 `1`（写入 unit 失败） | 创建 `systemd/user` 目录、创建临时文件、写入、同步或重命名失败，unit 不一定写出，且未调用 `systemctl`；核对目录权限与磁盘空间后重试 |
| `lattice daemon install` 退出 `1`（`daemon-reload` 或 `enable` 失败） | unit 已写出，但 `systemctl --user daemon-reload` 或 `enable` 失败；不执行后续步骤，也不探测后台；核对用户级 systemd 会话与错误输出后重试 |
| `lattice daemon install` 退出 `1`（`restart` 失败） | unit 已写出并启用，探测一次状态根上的后台并按三种情况给出提示与对端 pid：已有后台应答时报出对端 pid 并提示先执行 `lattice daemon stop` 再执行 `lattice daemon start`；对端协议版本不兼容时写出双方协议号与对端 pid；无后台应答时提示执行 `systemctl --user status lattice` |
| `lattice daemon install` 退出 `1`（`restart` 成功但后台不兼容） | unit 已写出并启用，已成功执行 `restart`，但状态根上应答的后台协议不兼容，诊断写出双方协议号：同目录文件较旧时安装与本前端同一批构建的 `lattice-daemon` 后执行 `lattice daemon restart`；运行的是别处文件时执行 `systemctl --user cat lattice` 核对生效的 unit 文件与 drop-in；后台较新时换用匹配的前端 |
| `lattice daemon install` 退出 `1`（`restart` 成功但连不上后台） | unit 已写出并启用，已成功执行 `restart`，但刚写入 unit 的状态根上没有后台在监听，或状态探测失败（附原始错误）：执行 `systemctl --user status lattice` 查看后台是否就绪后已退出，执行 `systemctl --user cat lattice` 核对生效的 unit 文件与 drop-in 是否覆盖了 `ExecStart` |
| `lattice daemon start` / `restart` 退出 `0` / `1` / `2` | 不支持 `--json`（传入退出 `2`）；状态根无法解析时退出 `2` 且不调用 `systemctl`；热路径单次调用 `systemctl --user start|restart lattice.service`，成功后探测一次状态根，协议一致的后台应答退出 `0`，`restart` 成功但构建身份不同时在 stderr 提示“协议兼容，但不是同一批构建”（`start` 不提示）；`restart` 随后查询会话库格式，以 `1` 退出的情形见下方“升级与输出字段适配”；协议不兼容或连不上后台时退出 `1`（`start` 沿用写出双方协议号的普通不兼容诊断；`restart` 遇到更旧后台时指出双方协议号、对端 pid 与实际运行的可执行文件，并按它是否为本前端同目录的 `lattice-daemon` 提示重装 `lattice-daemon` 或执行 `lattice daemon install`）；状态根上没有后台在监听时报出本前端的状态根，执行 `systemctl --user cat lattice` 核对 `--state-root`，要让服务改用该状态根时执行 `lattice daemon install`，并执行 `systemctl --user status lattice` 查看详情；探测失败时附原始错误；`systemctl` 失败时查 `LoadState`，若为 `not-found` 提示先执行 `lattice daemon install`，否则单次探测状态根按占锁后台 / 不兼容后台 / 无应答给出诊断并退出 `1` |
| `unconfirmed_operations == 0` | `daemon status` 文本依次输出中文后台状态摘要、`构建身份：…`、`IPC 协议：…`、`会话库格式：…` 与组件区块（无活跃或未挂载组件时为 `组件：无`）；同版本 `status --json` 与 `stop --json` 输出完整八字段 `epoch`、`build_id`、`protocol_version`、`store_format_version`、`stopping`、`owners`、`unconfirmed_operations` 与 `components`；人类可读 `stop` 保持原有单行停机摘要，返回后状态根已释放（跨版本控制帧 `--json` 输出 `{"cross_version":true,"method":"control",…}`，历史旧后台信号兜底 `--json` 输出 `{"cross_version":true,"method":"signal","peer_pid":…}` 并在 stderr 注明无法读取排空计数） |
| `unconfirmed_operations != 0` | 有未确认收尾的操作（`daemon stop` 退出 `1` 并在标准错误提示）；查相关 Session |
| `stopping` / `not_running` | 锁未放开或断连（`daemon status` 复核），或无后台运行 |
| 开发调试直接运行 `lattice-daemon` | `--state-root` 必填且须为绝对路径，其下用 `lattice/`；`--drain-timeout` 默认 `60s`，参数错误退出 `2`，状态根被占用退出 `3` 并附对端进程号；按 Ctrl-C（`SIGINT`）或发 `SIGTERM` 进入有界停机，排空完成退出 `0`，排空超时或排空中再次收到信号退出 `4`；故障注入限于隔离目录 |

### 升级与输出字段适配

| 结果 | 含义与下一步 |
| --- | --- |
| `incompatible_backend` | 本地 IPC 协议版本（当前为 `74`）与运行中后台不一致，报错写出双方协议号（例如 `后台协议 73，本前端 74`）；若后台较旧，执行 `lattice daemon restart` 切换到新后台；若后台较新，换用匹配的新前端；`lattice daemon restart` 报重启后后台仍较旧时，按其提示更新 `lattice-daemon` 或执行 `lattice daemon install` |
| `transport`（零字节断开） | 更早后台或崩溃断开；核对存活与版本，必要时执行 `systemctl --user stop lattice` 后重新启动服务 |
| `restart` / `install` 显示升级计划 | 会话库或 IM 台账需要从旧版本升级：两者独立推进，各自列出原版本、目标版本、副本路径与升级成功后将删除的旧副本，并说明升级后旧版本的 LATTICE 将无法读取对应数据。在终端中回答 `y` 才升级，直接回车或其他回答都不升级；不在终端中运行时，加上 `--upgrade-store` 才升级。任一项未升级或受阻时不影响另一项检查与升级，最终以 `1` 退出；IM 台账升级成功后后台会自动重新挂载 `"im"`，也可随时用 `lattice im reload --upgrade-ledger` 在不停机下单独升级 IM 台账 |
| 会话库已升级 | 以 `0` 退出，stdout 报出从哪一版升到哪一版、副本路径与已删除的旧副本；旧副本删除失败时在 stderr 警告，仍以 `0` 退出 |
| 已存在同名文件 | 目录中已有与副本同名的文件：不提问、不升级，以 `1` 退出。把提示中的文件移到其他目录，再加上 `--upgrade-store` 重新执行；不要在原目录里改成 `lattice.redb.v<版本>.bak` 这类名字，否则以后升级成功时会被当作旧副本删除 |
| 升级失败，确定未升级 | 包括提交前失败、提交返回错误后核对确认未升级，以及升级回复中断后重新查询确认未升级。会话库与已有的副本保持原样，以 `1` 退出；写过升级前的副本时报出副本路径，重试前要先把这个副本移到其他目录，否则重试会因已存在同名文件被拒绝 |
| 无法确认是否已升级 | 会话库可能已经升级，也可能未升级，以 `1` 退出，并报出升级前副本的路径；执行 `lattice daemon restart` 检查会话库，已升级时照常成功，仍需升级时按提示处理。副本的状态分两种情形：提交返回错误后核对也无法确认时，所有副本都保留；升级回复中断、重新查询也失败时，后台可能已经升级并删除了更早的副本，本次副本也可能没有写出。确认之前不要删除仍在的副本 |
| 会话库格式过旧，或转换链上有硬切 | 无法升级，库保持原样，以 `1` 退出；若要开始使用新的会话库，把库文件重命名或移到其他位置，新名称不以 `.bak` 结尾，下次新建会话时自动创建新库 |
| 会话库来自较新版本的 LATTICE | 以 `1` 退出；安装支持该格式的新版本 LATTICE |
| 拒绝 `*.git` 旧库 | 原库不变并列出路径；由人存档或删除后，下一次请求直接生效，无需重启后台 |

脚本字段对照：

| 接口 | 旧字段 | 现行字段 |
| --- | --- | --- |
| 尝试 `usage` | `prompt_tokens`、`completion_tokens`、`total_tokens` | `input`、`cache_read`、`cache_write`、`output`、`reasoning`、`usage_kind` |
| 已完成尝试 | 无结束原因字段 | `AttemptEndDetail::Completed.finish_reason`：新记录为 `{ kind, raw }`，v11 升级记录为 `null`；见[结束原因与结局](../../../architecture/session/steps.md#关闭-step-与-turn) |
| 停止尝试 | 无部分正文字段 | `end.partial_text`（已结束时 `progress.end.partial_text` 同值）：非空字符串或 `null`；历史停止尝试升级后为 `null`，见[尝试规则](../../../architecture/session/acceptance.md#模型请求与执行预算) |
| 尝试费用 | `estimated_cost_usd` | `cost: { usd, exact } \| null` |
| Turn 汇总 | 三项合计与估算费用 | `attempts`、`partial_attempts`、五项 `{ known, complete, overflowed }`、`cost`、`kind` |
| `session usage` | `total`、`turns[].ordinal` | `turns[].start_node`（文本表首列 `NODE` 显示 `@<start_node>`）、`path_total`、`session_total` |
| `configure`、提交、`head`、Turn 起点与对话条目 | 无设置操作与档位字段；`UserMessage` 存接受时事实，`TurnView` 含 `user_node`；`ConversationEntry` 包裹物理 `Node` 与 `ordinal`/`turn_start` | `configure` 返回 `head` 与 `adjustment`；提交携带 `trigger_channel`、`inputs` 与可选 `expected_settings` / `expected_position`；`head` 含 `agent`、`provider`、`model`、`effort`、`settings_version` 及窗口 `has_older`，`history` 带 `has_more`；扁平对话条目为 `input` / `context_op` / `step`（不再包裹物理 `Node` 或 `turn_start`、`ordinal`，仅 `Step 0` 顶层带 `agent_name`），`TurnView` 含 `start_node` 与 `input_nodes` |
| `models`、`auth status` | 无档位、状态或后台诊断 | `models` 含 `input`、`supported_efforts`、`availability`（表增 `EFFORTS`、`INPUT`、`AUTH`）；`auth status` 与登录结果中的 `ProviderAuthStatus` 含可选 `diagnostic` |
| `daemon status`、同版本 `daemon stop` | `epoch`、`stopping`、`owners`、`unconfirmed_operations`、`components` | 新增必填 `build_id: String`、`protocol_version: u8`、`store_format_version: u32`，其他五字段保留；`components` 仍为非 Disabled 组件列表 |
| `session turn` 槽位与工具错误 | `descriptor_identity`、`evidence`、分类错误对象 | `tool_identity`（无 `evidence`）；失败载荷为 `ToolError { code, message }` |
