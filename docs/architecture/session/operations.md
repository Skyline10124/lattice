---
status: active
---

# 实现模块与公开操作

> 所属领域：[会话与 Turn](README.md)

本文给出会话领域的调用层级与产品公开操作：前端经 `lattice-local` 发起的本地 IPC 操作、CLI 的命令与输出，以及退出码。各 crate 的职责与依赖边界见 [Crate 职责与依赖边界](../crates.md)，适用边界见[范围与禁止事项](concurrency.md#范围与禁止事项)。

## 调用层级

| 层级 | 组件 | 职责 |
| --- | --- | --- |
| 产品 IPC 协议 | `lattice-ipc` | 本地 IPC 的请求、响应、登录帧、错误与展示类型，单帧校验与对端核验 |
| 产品客户端门面 | `lattice-local` | 前端唯一的本地操作入口：`LocalClient` 发起单次请求，`LocalTurn` 驱动提交、观察、取消回执与退出交接，`LocalAuthLogin` 驱动登录交换 |
| 后台宿主入口 | `lattice-daemon` 调用 `lattice_server::serve` | 进程内 Rust 调用，不经 IPC：持有实例锁与 socket，启动组件与元数据调度，接收连接，收尾后经 `ServeExit` 把排空结果、实例锁与停机期限交还宿主 |
| 后台内部 | `lattice-server` 的私有模块 | `Service` 为本地 IPC 与进程内调用方提供同一套操作实现；`Backend` 管理准入、草稿清理、会话库句柄与视图；`Owner` 持有已接管操作的内存槽位，任务脱离请求连接运行，收尾后才移除；`TurnCoordinator` 是唯一的持久 Turn 协调者；组件托管器挂载进程内可选组件（如 `"im"`，见[IM 网关](../im.md)） |
| 领域与网关 | `lattice-agent`、`lattice-llm`、`lattice-conversation`、`lattice-context`、`lattice-session` | 单次模型尝试、模型请求网关、纯数据对话类型、模型上下文编辑与归约、会话库与领域事务 |

前端（`lattice-cli`、`lattice-tui`）只经下表的客户端入口与本地 IPC 完成工作，不直接调用后台内部。

## 本地 IPC 操作

| 用途与 IPC 消息 | 客户端入口（`lattice-local`） | 输入及前提 | 输出与效果 |
| --- | --- | --- | --- |
| 配置会话：`configure` | `LocalClient::configure_once`、`configure` | `New(SessionId)` 或 `Existing(SessionId)`、工作区路径（必须是存在的规范绝对路径，后台规范化后与传入值核对，不符返回 BadRequest），以及可选的 `agent`、`model`、`effort`、`node_names`；`New` 必须给出 `agent`，省略 `node_names` 时取 [`nodes.toml` 的 `default`](../cxp/gateway.md#默认名单) | 新建草稿会话并写入初始会话设置，或核对项目绑定后更新已有会话的设置；返回会话头与可选的档位调整，观察者收到新的会话头，见[会话设置](settings.md) |
| 解析会话身份：`resolve_session` | `LocalClient::resolve_session` | 完整 `SessionId` 或至少 4 个字符的前缀 | 精确身份优先，否则按前缀匹配；不足 4 个字符返回 BadRequest，无匹配返回 NotFound，多条匹配列出候选并返回 BadRequest |
| 查看会话：`list`、`log` | `LocalClient::list_sessions`、`log` | 无，或 SessionId | `list` 列出全部会话（含草稿会话）及其项目绑定、当前节点、节点数、更新时间与未关闭的最后一轮；`log` 给出项目绑定、当前位置、当前 agent 与未关闭的最后一轮，再以树形列出全部节点并标出当前位置 |
| 观察会话：`watch` | `LocalTurn`（`LocalClient::observe`、`follow_turn`、`start_turn`） | SessionId | 推送会话头、当前路径上最近几轮的对话条目、之后变化的条目与生成中的文字，见[观察与重连](recovery.md#观察与重连)；会话不存在时返回 NotFound |
| 查看会话头：`head` | `LocalClient::session_head` | SessionId | 返回与视图开头相同的会话头：当前位置、当前 agent、模型、provider、推理档位、CXP 节点名单（`node_names`）、设置版本、当前位置所属的一轮与它有没有 Owner、后台已知的执行诊断，以及窗口是否有更早历史。当前位置停在根、`Input` 或 `ContextOp` 节点时所属的一轮为空，所以不能据此判断草稿会话。会话不存在时返回 NotFound |
| 查看一个 Turn：`turn` | `LocalClient::turn`、`wait_for_turn` | TurnId | 返回这一轮的 `TurnSummary` 与全部 Step 节点；请求仍在准入时返回在途，没有这个请求时返回 NotFound；接受结果不明时用它找回 |
| 投喂输入：`feed` | `LocalClient::feed` | 已有会话、工作区路径、来源渠道、保序的文本与图片片段，可选期望位置 | 写入一条 `Input` 节点并推进当前位置，观察者实时收到新条目；不触发模型请求 |
| 上下文操作：`context_op` | `LocalClient::context_op` | 已有会话、工作区路径、`ContextOp`、供替换引用的图片，可选期望位置 | 写入一条 `ContextOp` 节点并推进当前位置，观察者实时收到新条目；编辑不合法返回 BadRequest |
| 独立触发：`trigger` | `LocalClient::trigger`、`start_trigger`、`start_trigger_submission` | 已有会话、TurnId、工作区路径、触发渠道，可选期望设置与期望位置；不携带新输入 | 有效上下文不满足 [`trigger` 的准入要求](acceptance.md#请求接受)时返回 BadRequest；否则与 `submit` 一样接受并执行一轮 |
| 提交：`submit` | `LocalClient::start_turn`、`start_submission`（返回 `LocalTurn`） | 已有会话、TurnId、工作区路径、触发渠道、一条或多条带渠道的输入，可选期望设置与期望位置 | 接受后由 `LocalTurn` 交付接受回执与观察更新，见[请求接受](acceptance.md#请求接受)与[请求身份与找回](recovery.md#请求身份与找回) |
| 检查有效上下文：`inspect` | `LocalClient::inspect` | SessionId 与可选位置（缺省为当前位置） | 纯只读，不受活跃 Turn 影响；会话或节点不存在时返回 NotFound |
| 查看用量：`usage` | `LocalClient::usage` | SessionId 或前缀 | 见[当前路径的用量查询](#当前路径的用量查询) |
| 模型候选：`models` | `LocalClient::models` | 按 provider 列出（可只要可用的），或指定一个模型 | 见[模型候选](../llm/models.md#模型候选) |
| 凭据与元数据：`auth_*` 与 `models_refresh` | `LocalClient::{auth_set, auth_login, auth_logout, auth_remove, auth_status, models_refresh}` 与 `LocalAuthLogin` | 见[凭据命令](../llm/credentials.md#凭据命令) | 录入与删除凭据（API key 与 Vertex OAuth client）、OAuth 登录与登出、provider 可用性状态；刷新模型目录，部分失败时返回失败来源与已更新部分 |
| IM 凭据与配置重载：`im_auth_*`、`im_reload` | `LocalClient::{im_auth_set, im_auth_remove, im_auth_status, im_reload}` | 平台名与密钥，或无参数 | 读写 IM 平台凭据，写删成功或收到重载请求后重新挂载 `"im"` 组件并返回挂载结果，见[IM 网关](../im.md#宿主托管重新挂载与-cli-接口) |
| 读取更早的对话：`history` | `LocalClient::history_before` | SessionId、节点 `before` 与轮数（1 到 100） | 沿父链往回取完整的若干轮，并标明是否还有更早历史，见[观察与重连](recovery.md#观察与重连) |
| 退回：`rewind` | `LocalClient::rewind` | SessionId、目标节点与工作区路径 | 核对项目绑定后把当前位置移到树上任意已有节点；之后的提交从那里分叉，原分支保留；不修改会话设置与工作区文件 |
| 请求取消：`cancel` | `LocalTurn::cancel`，或 `LocalClient::cancel` | TurnId | 登记取消意图并返回后台是否接管；持久结局另行查询 |
| 查看与停止后台：`status`、`stop` | `LocalClient::{status, probe_status, stop}` | 当前本地后台 | `status` 返回后台状态：代次、构建身份、协议号、支持的会话库格式、是否停机中、Owner 数、未确认收尾的操作数与非 `Disabled` 的组件状态。`stop` 关闭新准入，等已接管操作收尾、socket 撤下、实例锁可取得后返回；对协议更旧的后台改用版本无关的控制帧，历史旧后台以信号兜底，协议更新的后台拒绝；限时内锁仍未放开时报 Stopping |
| 会话库格式查询与升级：`store_format`、`upgrade_store` | `LocalClient::{store_format, upgrade_store}` | 无 | 见[格式升级](../storage.md#格式升级)；升级期间拒绝用到会话库的请求，格式查询等升级结束后再回答 |
| IM 台账格式查询与升级：`im_ledger_format`、`upgrade_im_ledger` | `LocalClient::{im_ledger_format, upgrade_im_ledger}` | 无 | 见[IM 台账格式升级与迁移](../im.md#im-台账格式升级与迁移)；升级成功后重新挂载 `"im"` |

### 写操作的错误优先级

`submit`、`trigger`、`feed` 与 `context_op` 按同一顺序判定错误，先命中的先返回：

```text
1. TurnId 已在途（仅 submit 与 trigger）                  → Conflict(turn_id_used)
   后台停机中                                            → Stopping
   全局 Owner 已满                                       → Busy
2. TurnId 已存在于会话库（仅 submit 与 trigger）          → Conflict(turn_id_used)
3. 工作区路径不规范                                      → BadRequest
   会话不存在                                            → NotFound
   项目绑定不符                                          → Conflict(binding_mismatch)
4. 同一会话已有活跃 Owner                                → Busy
5. 输入格式、图片字节与摘要不合法                          → BadRequest
6. 会话执行锁被占用                                      → Busy
   期望设置不符                                          → Conflict(settings_changed)
   期望位置不符                                          → Conflict(position_changed)
7. 网关配置、模型、工具目录与发送前预检                     → 按请求接受的规则拒绝
8. 写事务内再次核对项目绑定、设置版本与位置                  → 同第 3、6 步
```

已存在的 TurnId 立即返回冲突，重发不承担找回职责。输入限制见[输入与传输限制](concurrency.md#输入与传输限制)，第 7 步的拒绝原因见[请求接受](acceptance.md#请求接受)。

## CLI

### 子命令

- `lattice session`：`send`、`feed`、`context-op`、`trigger`、`inspect`、`rewind`、`list`、`log`、`turn`、`usage`、`cancel`；顶层 `lattice run` 是 `session send` 的别名。
- `lattice daemon`：`status`、`start`、`restart`、`stop`、`install`。
- `lattice im`：`auth`（`set`、`remove`、`status`）与 `reload`（`--upgrade-ledger` 不停机升级 IM 台账并重新挂载），见[IM 网关](../im.md#宿主托管重新挂载与-cli-接口)。
- 凭据与模型的命令 `lattice auth`、`lattice models` 见[凭据命令](../llm/credentials.md#凭据命令)。
- 各子命令的参数以 `--help` 为准，常用组合见[使用说明](../../usage.md)。

### 后台服务命令

`daemon install` 写出用户级 `lattice.service` 并启用、重启服务；`daemon start` 与 `daemon restart` 是 `systemctl --user start|restart lattice.service` 的薄封装。三者都不支持 `--json`，并遵守：

- 先解析本前端的状态根，解析失败时退出 `2`，不调用 `systemctl`。
- `systemctl` 成功后探测一次状态根：只有协议一致的后台应答才算成功；协议不兼容、没有后台在监听或探测失败时退出 `1` 并给出下一步。
- `restart` 与 `install` 成功但后台的构建身份与本前端不同时，在 stderr 提示“协议兼容，但不是同一批构建”，退出码不变；`start` 不提示。构建身份按字符串比较：双方都为“未知”时相同，只有一方为“未知”时不同。
- `restart` 与 `install` 随后分别检查并升级会话库与 IM 台账，任一项受阻不影响另一项，两项都成功才退出 `0`：
  - 需要升级时，在终端中经用户确认才升级；不在终端中运行时加 `--upgrade-store` 才升级。
  - 不存在、已是当前格式或已升级为成功；确定未升级时退出 `1`，原文件保持原样。
  - 升级回执丢失时，先重新查询一次格式再按查询结果报告；仍无法确认是否已升级时也退出 `1`，并提示执行 `lattice daemon restart` 检查，规则见[格式升级](../storage.md#格式升级)与 [ADR 0015](../../adr/0015-retain-sessions-across-store-format-upgrades.md#5-由升级命令触发)。

### 提交：`session send`

`session send` 新建会话时必须给出 `--agent`；`--expected-position` 只能与 `--session` 同用。它先连接已经运行的后台（未运行时输出 `not_running` 并退出 `1`），再按以下顺序执行：

1. 带 `--session` 时解析会话前缀，否则生成新的 SessionId；生成 TurnId 后**先输出写明身份的 `submit` 记录**，再读取当前目录。之后无论在哪一步中断，都能按这条记录中的 TurnId 找回；中断在提交发出之前时，查询返回 NotFound。
2. 读取图片并在本地预检单轮上限与帧长；未通过时输出 `rejected` 回执并退出 `2`，不执行 `configure`，因此不会留下草稿会话。
3. 决定是否先执行 `configure`：不带 `--session` 时执行 `configure(New)`；带 `--session` 且给出了 `--agent`、`--nodes`、`--model` 或 `--effort` 之一时执行 `configure(Existing)`，都没给时跳过。
4. 执行了 `configure` 时按结果继续（`configure` 只发一次，重跑命令是安全的，见[configure 的找回](recovery.md#configure-的找回)）：

   | 结果 | CLI 的输出与后续 |
   | --- | --- |
   | `configured` | 输出 `configure` 记录（人类可读模式在档位被自动调整时打印一行提示），进入提交 |
   | `rejected` | 输出 `configure` 记录，再以同一个错误输出 `submit` 的 `rejected` 回执 |
   | `unknown` | 输出 `configure` 记录，再输出 `submit` 的 `not_accepted` 回执，退出 `1` |

5. 提交前重读图片，核对内容未变；变化或读取失败时输出 `rejected` 回执并退出 `2`，不发出 `submit`。

`session trigger` 不写入新输入，直接基于当前有效上下文触发一轮；给出 `--agent`、`--model` 或 `--effort` 之一时先执行 `configure(Existing)`。它与 `session send` 共用流式渲染、取消交接、输出记录与退出码。

### 上下文命令

- `session feed` 写入文本与图片，不触发推理；`session context-op` 按命令行出现的顺序组装多条编辑；`session inspect` 只读检查当前或指定位置的有效上下文。
- 三者以位置参数接收已有会话（支持唯一前缀），本地预检不通过时直接退出 `2`，不连接后台。
- `context-op` 的图片参数接受 `<media_type>:<byte_length>:<sha256_hex>`（与 `session inspect` 输出的格式一致）或 `@<PATH>`。

### 流式输出与回执

`session send`、`session trigger` 与 `session turn --follow` 的 `--json` 输出 JSONL，只放行归属本轮 TurnId 的 `Step` 条目与文字，共八种记录：

| 记录 | 内容 |
| --- | --- |
| `submit` | 发出请求前一条写明 TurnId 与 SessionId；结束时一条写明回执结果 |
| `configure` | 会话配置结果：`configured`、`rejected` 或 `unknown` |
| `cancel` | 取消回执 |
| `head` | 会话头 |
| `entry` | 对话条目，读者按 `node` 覆盖 |
| `text` | 生成中的文字 |
| `connection` | 观察连接结束、空闲超时或出错 |
| `error` | 不属于这次提交的错误，例如生成身份之前的使用错误或会话前缀解析失败 |

结局在本轮最后一个 Step 条目的 `TurnSummary` 中，不另设结束记录。没有执行 `configure` 时没有 `configure` 记录。

人类可读跟随输出按节点与请求序号补齐持久停止正文，前后请求正文间空一行；每次停止正文输出后刷新 stdout，并在 stderr 输出一次 `提示：第 {n} 次请求已中断，回复不完整`，序号从 1 开始。`--json` 沿用上述记录，停止正文由 `entry.step.attempts[*].end.partial_text` 承载。

写明身份的 `submit` 之后，这次提交以一条回执结束（进程被杀除外）：

| 回执 | 含义 | 退出码 |
| --- | --- | --- |
| `accepted` | 已接受这一轮 | 按结局，见[退出码](#退出码) |
| `rejected` | 后台拒绝（含配置拒绝） | BadRequest、NotFound、Conflict 为 `2`，其他为 `1` |
| `not_accepted` | 确定未被接受：按 TurnId 查询为 NotFound、取消发生在请求发出之前，或前置 `configure` 结果为 `unknown` | `1` |
| `unknown` | 结果不明 | `1` |

回执来自按 TurnId 查询时标记 `recovered`。

### 查看一轮与取消

- `session turn` 给出 `TurnSummary`，并按步骤序号列出该轮全部 Step 节点的进度、结束方式、尝试与槽位结果。停止尝试有正文时，在该次请求下方标明序号和“回复不完整”，正文按 JSON 字符串转义为一行。输出不含冻结配置中的秘密。请求仍在准入时输出在途说明并退出 `0`。这是命令行按 TurnId 读取一轮的唯一入口。
- `session turn --follow` 遇到请求在准入时等它结束；已接受则观察这一轮直至结束；这一轮已结束且条目不在当前视图中时，只给结局、不给回复正文；没有这个请求时报告 NotFound 并退出 `2`。
- `session cancel <SESSION_ID>` 取消会话当前正在执行的一轮，并输出它的 TurnId；已接管、未接管或没有可取消的一轮时退出 `0`；取消结果不明时输出状态为 `unknown` 的取消记录并退出 `1`；会话不存在时退出 `2`。

`LocalTurn` 交付提交与取消的回执。普通退出使用 `detach` 取得最后已知的提交、取消与诊断，或由 Drop 停止本地后续工作；两者都不新增取消。

公开类型与方法见[本地客户端门面](../../../crates/lattice-local/src/lib.rs)、[本地连接与单次请求](../../../crates/lattice-local/src/client.rs)、[LocalTurn 与客户端结果类型](../../../crates/lattice-local/src/operation.rs)、[IPC 协议与结果类型](../../../crates/lattice-ipc/src/types.rs)、[后台协调入口](../../../crates/lattice-server/src/lib.rs)及[后台宿主二进制入口](../../../crates/lattice-daemon/src/main.rs)，命令用法见[使用说明](../../usage.md)。

## 退出码

命令的退出码与 Turn 的结局分开判读：

| 退出码 | 含义 |
| --- | --- |
| `0` | 命令成功。`run`、`session send`、`session trigger` 与 `session turn --follow` 表示这一轮 Completed（含带 Warn notice）且读取完整；`session feed`、`session context-op` 与纯查询（含 `session inspect`）表示写入或读取成功（业务结局看 `TurnSummary`）；`lattice im reload` 表示挂载结果为 `Mounted` 或 `Disabled`；`lattice im auth set\|remove\|status` 表示凭据读写或状态查询成功（即使随后挂载结果为 `Unmounted` 或 `Disabled`）；`daemon status` 在 `unconfirmed_operations == 0` 时返回 `0`（可选组件未挂载不影响后台健康退出码）；`lattice-daemon` 表示在途工作排空完成且无运行错误 |
| `1` | 执行、观察或读取失败：这一轮 Failed（含 `StepEnd::Finish` 按[关闭 Step 与 Turn](steps.md#关闭-step-与-turn)推导的失败），已知 Completed 但观察或正文读取失败，回执为 `not_accepted` 或 `unknown`，后台未运行（`not_running`），`lattice im reload` 返回 `UsingPreviousConfiguration` 或 `Unmounted`，`daemon status`、`daemon stop` 读到非零 `unconfirmed_operations`（`daemon stop` 另在标准错误提示有未确认收尾的操作），以及其余行之外的后台与运行错误（如 `Busy`、`Stopping`、`Transport`） |
| `2` | 使用错误或取消：参数错误（含 `session send`/`run` 无 `--session` 传 `--expected-position`、`session context-op` 无编辑项或 `--image` 位置不当、`lattice-daemon` 缺 `--state-root`、相对路径、无效或溢出的 `--drain-timeout`，`lattice daemon install` 找不到同目录有效用户可执行的 `lattice-daemon` 或可执行路径 / 状态根含无法写入 systemd unit 的字符，`lattice daemon install\|start\|restart` 传入 `--json`，以及 `lattice im auth set\|remove` 传入不受支持的平台名或无效凭据文本），后台错误 `BadRequest`（含配置拒绝）、`NotFound`、`Conflict`（含 `position_changed` 与 `settings_changed`），以及这一轮 Cancelled |
| `3` | `lattice-daemon` 取不到 `owner.lock`（状态根已被另一个后台占用，能连上已发布 socket 时附对端进程号） |
| `4` | `lattice-daemon` 排空超时，或排空期间收到 `SIGTERM`、`SIGINT`；在途操作停止写入，见[停止后台](recovery.md#停止后台) |

## 凭据命令与私有交换

凭据命令经后台执行，规则见[模型接入合同](../llm/credentials.md#凭据命令)。登录占一个普通连接，不建立 Turn Owner：前端发 `auth_login {provider}`，后台在同一连接交付 `auth_login_authorization {authorization_url}`；前端可以发送 `action=callback {url}` 或 `action=cancel`，后台最后给 `auth_login_result`（`signed_in`、非敏感状态及可选的目录刷新结果，或 `cancelled`）或安全错误。具有独立账号目录的 provider（如 `chatgpt`）在凭据保存后拉取目录，目录失败随 `signed_in` 返回警告、不撤销登录；使用共享目录元数据（如 `vertex`）的 provider 省略 `catalog` 字段。浏览器直接回调无需前端续消息。新消息与其载荷严格拒绝未知字段，URL 只在私有登录消息中传输。

前端 EOF、取消或传输失败会取消未提交的登录；后台负责必要文件工作的监督收尾。凭据文件发布是成功提交点，发布后断线或迟到取消不回滚，结果不明时用 `auth status` 核验。logout/remove 的结果显式带撤销状态，remove 同时保留是否删除材料的含义。

## 当前路径的用量查询

`usage` 在一个读事务内固定 Session 的当前位置，沿父链到根，按 `Step 0` 分组并按路径先后返回。退回轮中某个 Step 时，当前路径只累计该 Step 及其祖先中的尝试。每轮给出 `turn_id`、该轮 `Step 0` 的节点号 `start_node`、该轮的 `provider` 与 `model`，以及 `usage`。返回对象为 `{ session_id, position, turns, path_total, session_total }`，逐轮 `usage`、`path_total` 与 `session_total` 均按[尝试计量与完整性](steps.md#关闭-step-与-turn)派生。`path_total` 汇总当前路径；`session_total` 汇总该会话全部节点的尝试，包含 rewind 后留存的分支，每个节点只计一次。

当前位置为根、`Input` 或 `ContextOp` 时，只汇总祖先路径上已有的轮次；祖先路径没有任何 `Step` 时，`turns` 为空、`path_total` 为空和，`session_total` 仍包含已有分支。路径止于 `Reserved` 的 `Step 0` 时保留该轮，没有尝试的空和由 `attempts=0` 表达。已发出但没有结果的尝试与执行者消失后留下的尝试同样参与汇总。

`lattice session usage` 的文本表逐轮列出当前路径的用量与费用，首列为 `@<start_node>`，末尾两行为“当前路径合计”与“全会话合计”，分别对应 `path_total` 与 `session_total`，所以全会话合计可能大于逐轮之和。没有任何尝试报告的计数显示 `-`，已知零显示 `0`，溢出的小计附 `(overflow)`；金额只按[费用估算](../llm/usage.md#费用估算)显示确切、估算或未知。`--json` 输出上述结构化对象。
