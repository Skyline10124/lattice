---
status: active
---

# 验证操作指南

本文规定动手验证的原则：用什么产物，在什么环境运行，怎样判读结果，怎样使用证据。具体操作见[手动操作卡片](scenarios/README.md#手动操作)；选择验证范围见[工程规范](engineering.md#验证)；测试分层与证据要求见[测试工程](testing.md)。

## 产物

| 原则 | 做法 |
| --- | --- |
| 构建前后台二进制 | 用 `cargo build -p lattice-cli -p lattice-daemon --bins` 构建前端 `lattice` 与后台 `lattice-daemon` |
| 被测二进制与验证对象相符 | `LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` 指向当前产物的绝对路径；`cargo test -p lattice-system-harness` 的工作目录是 crate 目录，相对路径会落在那里；worktree 中指向本 worktree 的产物。见[被测二进制](testing.md#被测二进制) |
| 测试与产品的 profile 分开 | `cargo test --release` 只切换测试自身的 profile；验证 release 产品时，先构建 release 产物并更新 `LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` |
| 带 feature 的产物只用于对应场景 | 假工具与崩溃屏障场景使用带 `lattice-server/test-fake-tools`、`lattice-server/test-crash-barriers` 的 `lattice-daemon` 产物（`cargo xtask ci` 第二轮也会用它覆盖 `target/debug/lattice-daemon`）；之后做普通验证前先重新构建无 feature 的 `lattice-daemon` |
| 工具链固定 | Rust 工具链版本以 [`rust-toolchain.toml`](../../rust-toolchain.toml) 为准 |

## 环境与后台

- 后台（`lattice-daemon`）在启动时按自己的宿主环境确定配置目录、全局 agents 目录与 TLS 根（带 `test-fake-tools` 的测试构建还会读取逗号分隔的 `LATTICE_TEST_TOOLS` 注册假工具），之后保持不变；`providers.toml` 与凭据在每次请求时重读。更换决定这些位置、TLS 根或假工具名单的环境后，重启后台使新环境生效。规则见[配置来源与后台启动](../architecture/session/acceptance.md#配置来源与后台启动)。
- 找回与重连使用原用户、状态根与会话身份；状态根的解析见[私有状态根](../architecture/storage.md#私有状态根)。跨 IPC 协议版本（当前为 `73`）升级后台时，新旧二进制互连普通请求会报 `incompatible_backend`（写出双方协议号，连接存活时附对端 pid）；日常部署执行 `lattice daemon restart`（或重新执行 `lattice daemon install`）。开发调试中直接启动的隔离后台，可由新前端执行 `lattice daemon stop` 跨版本停下更旧后台（优先经 `LTCTRL\0\x01` 控制帧，历史旧后台经 `pidfd` 发送 `SIGTERM` 兜底），确认进程退出后再启动新版；适用范围见[宿主平台](../architecture/platform.md)。重启后后台仍较旧时命令退出 `1` 并指出实际运行的 `lattice-daemon`。
- 崩溃注入与强制清理只在隔离的状态根上进行，例如以 `lattice-daemon --state-root <绝对路径>` 启动的后台。

| 入口 | 与后台的关系 |
| --- | --- |
| `lattice` 的 `run`、`session`、`tui`、`auth`、`im`、`models`、`daemon status`、`daemon stop` | 只连接当前状态根已经运行的后台；后台未运行时报中文 `not_running` 并退出 `1`（不会自动启动后台）；其中 `daemon stop` 另支持跨版本停止更旧协议后台 |
| `lattice daemon install [--drain-timeout <时长>] [--upgrade-store]` | 核验同目录下当前有效用户可执行的 `lattice-daemon`，写出用户级 `lattice.service` 并依次执行 `systemctl --user daemon-reload`、按该文件绝对路径的 `systemctl --user enable` 与 `systemctl --user restart lattice.service`（不支持 `--json`），成功后探测一次状态根，不兼容或连不上时退出 `1`；成功但构建身份不同时在 stderr 提示“协议兼容，但不是同一批构建”；协议一致时再查询会话库格式，按[格式升级](../architecture/storage.md#格式升级)处理：库不存在、已是当前格式或已升级时退出 `0`；确定未升级（未确认、已有同名文件、无法升级或升级失败）时退出 `1`，会话库保持原样；无法确认是否已升级时也退出 `1`，这时会话库可能已经升级，按提示执行 `lattice daemon restart` 检查 |
| `lattice daemon start`、`lattice daemon restart [--upgrade-store]` | 薄封装 `systemctl --user start|restart lattice.service`（不支持 `--json`），成功后探测一次状态根，不兼容或连不上时退出 `1`；`restart` 成功但构建身份不同时在 stderr 提示“协议兼容，但不是同一批构建”，`start` 不提示；协议一致时 `start` 退出 `0`，`restart` 再查询会话库格式，按[格式升级](../architecture/storage.md#格式升级)处理，退出码同 `install`；失败时区分未安装 unit 与状态根被占用并附对端进程号诊断 |
| `lattice-daemon --state-root <绝对路径> [--drain-timeout <时长>]` | 由用户级服务启动，开发调试与隔离测试可直接运行；启动时以 `0700` 准备 `~/.lattice/im` 并建立 `inotify` 配置监视，就绪后经 `$NOTIFY_SOCKET` 发出 `READY=1`，可由 `SIGTERM`、`SIGINT`、同版本 IPC `stop` 或版本无关控制帧 `LTCTRL\0\x01` 停机并在排空开始时发出 `STOPPING=1` |

## 判读结果

命令的退出码与 Turn 的结局分开判读：

| 退出码 | 含义 |
| --- | --- |
| `0` | 命令成功。`run`、`session send`、`session trigger` 与 `session turn --follow` 表示这一轮 Completed（含带 Warn notice）且读取完整；`session feed`、`session context-op` 与纯查询（含 `session inspect`）表示写入或读取成功（业务结局看 `TurnSummary`）；`lattice im reload` 表示挂载结果为 `Mounted` 或 `Disabled`；`lattice im auth set\|remove\|status` 表示凭据读写或状态查询成功（即使随后挂载结果为 `Unmounted` 或 `Disabled`）；`daemon status` 在 `unconfirmed_operations == 0` 时返回 `0`（可选组件未挂载不影响后台健康退出码）；`lattice-daemon` 表示在途工作排空完成且无运行错误 |
| `1` | 执行、观察或读取失败：这一轮 Failed（含 `StepEnd::Finish` 按[关闭 Step 与 Turn](../architecture/session/steps.md#关闭-step-与-turn)推导的失败），已知 Completed 但观察或正文读取失败，回执为 `not_accepted` 或 `unknown`，后台未运行（`not_running`），`lattice im reload` 返回 `UsingPreviousConfiguration` 或 `Unmounted`，`daemon status`、`daemon stop` 读到非零 `unconfirmed_operations`（`daemon stop` 另在标准错误提示有未确认收尾的操作），以及其余行之外的后台与运行错误（如 `Busy`、`Stopping`、`Transport`） |
| `2` | 使用错误或取消：参数错误（含 `session send`/`run` 无 `--session` 传 `--expected-position`、`session context-op` 无编辑项或 `--image` 位置不当、`lattice-daemon` 缺 `--state-root`、相对路径、无效或溢出的 `--drain-timeout`，`lattice daemon install` 找不到同目录有效用户可执行的 `lattice-daemon` 或可执行路径 / 状态根含无法写入 systemd unit 的字符，`lattice daemon install\|start\|restart` 传入 `--json`，以及 `lattice im auth set\|remove` 传入不受支持的平台名或无效凭据文本），后台错误 `BadRequest`（含配置拒绝）、`NotFound`、`Conflict`（含 `position_changed` 与 `settings_changed`），以及这一轮 Cancelled |
| `3` | `lattice-daemon` 取不到 `owner.lock`（状态根已被另一个后台占用，能连上已发布 socket 时附对端进程号） |
| `4` | `lattice-daemon` 排空超时，或排空期间收到 `SIGTERM`、`SIGINT`；在途操作停止写入，见[停止后台](../architecture/session/recovery.md#停止后台) |

- `configure` 只发一次：结果不明时，CLI 输出 `configure` 的 `unknown` 记录与 `submit` 的 `not_accepted` 回执并退出 `1`（提交尚未发出），由用户重跑命令；TUI 显示警告，实际生效的设置以 `watch` 推送的会话头为准。规则见 [configure 的找回](../architecture/session/recovery.md#configure-的找回)。
- `submit` 的接受结果不明时，按第一条 `submit` 记录中的 TurnId 查询（`session turn`）。查到即已接受；在途就稍后再查；NotFound 才重新发送，重新发送会生成新的 TurnId。规则见[请求身份与找回](../architecture/session/recovery.md#请求身份与找回)。
- 过滤执行测试时，从输出确认目标测试实际运行；需要完整名称时加 `-- --exact`。

## 使用证据

- 只把与当前提交、产物身份相符的记录当作验证依据；下载 CI 产物后先核对对应提交。
- 读 harness bundle 时，依次区分主断言、命令终止与输出完整性、清理或扫描错误。只有失败的场景写 bundle，核对目录时间，确认属于本轮运行。
- 证据的保存与脱敏规则见[失败证据](testing.md#失败证据)，查看方法见[查看证据](scenarios/manual/evidence.md)。

## 门禁

三个门禁都执行相同的[两轮验证与带 feature 的 clippy](testing.md#验证集与显式-feature)，差异如下（具体步骤以链接的文件为准）：

| 门禁 | 触发 | 独有的检查 | 不包含 |
| --- | --- | --- | --- |
| 本地 [`xtask ci`](../../xtask/src/ci.rs) | 手动 | 工具链预检；逐 crate 测试带超时 | rollout |
| 普通 CI [`ci.yml`](../../.github/workflows/ci.yml) | `main` push 与所有 PR | 只改 `.md` 的 PR 只运行 `docs-check` | rollout |
| [`full-gate`](../../.github/workflows/full-gate.yml) | 每日定时与手动 | 运行无测试 feature 的 alpha rollout，通过后按[条件](testing.md#ci-与发布证据)更新 `nightly` 预发布 | `docs-check` |

运行重型验证之前，核对并行的编译任务、内存与磁盘余量；资源限制按[工程规范](engineering.md#验证)执行。
