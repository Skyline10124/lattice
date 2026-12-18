---
status: active
---

# 线格式和调用规则

[上下文交换协议](README.md)规定调用方与 CXP 节点如何交换目录、调用操作并查证结局。下文的字节数按紧凑 UTF-8 JSON 计算。

## 节点名与连接

节点名匹配 `[a-z][a-z0-9_]{0,31}`，并排除 Starlark 关键字与脚本全局环境的内置名称。双方共用 [`RESERVED_NODE_NAMES` 与 `node_socket_path`](../../../crates/lattice-cxp/src/node.rs)。Unix 域套接字路径为 `$HOME/.lattice/nodes/<名字>.sock`，文件名去掉后缀即节点名。

| 角色 | 动作 |
| --- | --- |
| CXP 节点 | 启动时以 `0700` 创建缺失的 `.lattice/` 和 `nodes/` 目录，对 `nodes/<名字>.lock` 取独占锁。取不到锁时报错退出，取到后才删除同名旧套接字并绑定，运行期间持锁 |
| 调用方 | 连接前核对目录与套接字的属主均为当前用户，目录不可由同组或其他用户写入。连接后用 `SO_PEERCRED` 核对对端 UID 等于当前有效 UID。任一检查失败即停止连接 |

## 线格式与五个操作

每帧为 4 字节大端 `u32` 长度前缀与其后的 UTF-8 JSON 负载。前缀只计负载，单帧负载至多 8 MiB。发送方在写出前核对长度，接收方读完前缀后先核对上限，再分配并读取正文。帧边界上的流结束表示正常断开，帧内结束表示截断。

帧对象为 `{ request_id: u64, message }`。调用方分配连接内唯一的请求编号，CXP 节点在回复中原样带回。在途调用等待期间，同一连接可并发传送取消与查询。消息以 `type` 区分，下表列出标签和同层字段。JSON 整数在有符号或无符号 64 位范围内保持精确，其余数值按双精度浮点数表示。

| 调用方请求 | CXP 节点回复 |
| --- | --- |
| `hello { supported_versions }` | `hello_ok { version, node_id, capabilities }` 或 `hello_unsupported { supported_versions }` |
| `describe` | `describe_ok { catalog_digest, environment_summary, private_paths, ops, records, skills }` |
| `execute { call_id, catalog_digest, handle, method, arguments, remaining_ms, output_limit }` | `execute_result { outcome }` 或 `rejected { code, message }` |
| `cancel { call_id }` | `cancel_ok` |
| `receipt { call_id }` | `receipt_result { lookup }` |

`call_id = { invocation_id: UUID 字符串, ordinal: u32 }`。调用方在同一次工具调用内从零连续分配序号。取消和查询使用完整调用身份，可跨连接发出。

### 版本与握手

当前 `CXP_VERSION` 为 `2`，版本号为 `u32`。双方每个构建只支持一个版本，版本列表只含该版本。升级版本时双方一起升级并重启。`hello` 与 `hello_unsupported` 的形状跨版本固定。

1. 调用方建连后先发 `hello`。握手完成前收到其他请求，CXP 节点立即关闭连接。
2. 没有共同版本时，CXP 节点回复 `hello_unsupported` 后关闭连接。调用方报告节点名与双方版本。对端在握手中直接断开时，调用方报告握手中断。
3. 版本相同时，CXP 节点回复 `hello_ok`。`capabilities` 包含结算宽限 `settle_grace_ms` 和回执保留期 `receipt_retention_ms`，均为 `u64` 毫秒数。调用方记录实例身份，重连时发现 `node_id` 不一致即关闭连接。

## 目录与形状校验

CXP 节点从配置、授权与操作声明构造静态目录 `Catalog`，包含目录摘要、环境简述、私有路径、操作与记录声明。每次 `describe` 将静态目录和本次技能索引组合为 `DescribeOk`，在线上仍为同层字段。调用方保存通过校验的完整回复，后续调用带上静态目录的摘要。

```text
EnvironmentSummary = { handles: [Handle], seams: [Seam] }
Handle     = { name, kind, effects: [EffectKind], modes: [Mode], attributes: 对象, path? }
Seam       = { from, to, direction, policy }
OpDecl     = { handle_kind, method, docs, params: [{ name, ty }], returns, effects: [EffectKind] }
RecordDecl = { name, fields: [{ name, ty, docs }], docs }
SkillEntry = { name, description, handle, path }
Ty         = Bool | String | Int | Float | Option(Ty) | List(Ty) | Record(名字)
ReturnType = Unit | Direct(Ty) | Result { ok: Ty 或 null }
```

`Ty` 和 `ReturnType` 使用外部标签，无数据的变体编码为名称字符串，带数据的变体以名称为对象键，例如 `{"Result":{"ok":{"List":{"Record":"Entry"}}}}`。说明文字 `docs` 可缺省，空值编码为 `null`。目录句柄的 `path` 给出真实路径，无值时省略。`private_paths` 是 CXP 节点的私有路径列表。技能条目的 `path` 表示相对句柄根的技能文件路径。

静态目录的构造与解码共用下表的静态字段检查。节点在单帧限制内完整发送本次技能索引，接收端解码时核对索引大小和句柄引用。任一项失败即拒绝整个目录。标识符匹配 `[A-Za-z_][A-Za-z0-9_]*` 并排除 [Starlark 关键字](../../../crates/lattice-cxp/src/node.rs)。所有枚举只接受已定义的取值。

| 对象 | 条件 |
| --- | --- |
| 环境简述 | 至多 4,096 字节。句柄名与种类均为标识符，名字唯一。每条边的两端都指向已列出的句柄 |
| 句柄路径与私有路径 | 均为绝对路径，不含 `.` 或 `..` 分量 |
| 记录 | 记录名与字段名均为标识符。记录名唯一，同一记录内字段名唯一 |
| 操作 | `handle_kind`、`method` 与参数名均为标识符。种类和方法的组合唯一，同一操作内参数名唯一 |
| 类型引用 | 字段、参数及返回类型引用的每个记录都已声明 |
| 技能索引 | 单个 CXP 节点的 `skills` 数组至多 16,384 字节，超限直接拒绝。每条技能指向已列出的句柄 |
| 目录摘要 | 64 位小写十六进制字符串 |

CXP 节点计算 `catalog_digest` 时，以 `ops`、`records`、`environment_summary`、`authorization` 为仅有的四个顶层键，对规范 JSON 求 SHA-256。`authorization` 包含当前授权，技能索引和私有路径不参与。各层对象按键的 UTF-8 字节序排列，数组保序，字符串与数值按 `serde_json` 标准表示紧凑编码。

### 句柄与跨句柄的边

每个操作作用于一个句柄，声明可能产生的效果种类。句柄的使用模式 `Mode` 为 `Read` 或 `ReadWrite`。效果种类 `EffectKind` 包括可寻址状态变更 `Write`、子进程或设备动作 `Exec` 和网络外发或物理信号输出 `Emit`。只读操作的效果列表为空。

CXP 节点按授权静态推出跨句柄的边。`Integrity` 表示在起点写入的内容可在终点执行，`Confidentiality` 表示从起点读到的内容可经终点外发。跨越时按 `policy` 处理，`Allow` 放行，`Deny` 以 `Failed` 结束调用，错误码为 `SeamBlocked`。跨越本身不记作效果。

### 值的 JSON 编码

调用方按操作声明编码，CXP 节点按同一规则读取参数并编码成功值。布尔值和字符串直接对应 JSON 的布尔值和字符串，整数与浮点数沿用[线格式的数值表示](#线格式与五个操作)。

| 对象 | 编码 |
| --- | --- |
| `arguments` | 以参数名为键的对象，含全部声明参数。无参数时为 `{}` |
| `Option(T)` | 无值时为 `null`，有值时按 `T` 编码 |
| `List(T)` | JSON 数组，按原顺序逐项编码 |
| 记录 | 以字段名为键的对象，含全部声明字段。无值的可选字段也要写为 `null` |

## 受理与结局

调用方用 `handle` 指定句柄名，`method` 指定方法，`arguments` 只含普通值。`remaining_ms` 是剩余执行预算，`output_limit` 是成功返回值的字节上限，二者均为 `u64`。CXP 节点按以下顺序检查。

```text
若 call_id 已有记录（含围栏）                                  → 拒绝 DuplicateInvocation
若 catalog_digest 与当前目录不符                              → 拒绝 CatalogMismatch
若句柄或使用模式未获授权、操作不存在、参数非法，
或 output_limit 超过 MAX_OUTPUT_LIMIT 或低于该操作下限       → 拒绝 InvalidRequest
否则                                                         → 持久登记 Pending，再执行
```

拒绝的投递不执行、不产生回执、不改动调用记录。调用方遇到重复投递时[对账](#结算期限与对账)，其余拒绝按 `Failed` 处理，保留原错误码与说明。已受理调用以 `execute_result` 回复，`outcome` 以 `kind` 区分。

| 结局 | 携带字段 | 含义 |
| --- | --- | --- |
| `Succeeded` | `content, receipt_summary` | 操作成功，交回 JSON 值 |
| `Failed` | `error, receipt_summary?` | 操作失败，`ToolError` 包含开放的字符串错误码 `code` 与说明 `message` |
| `Cancelled` | `receipt_summary?` | 调用被取消 |
| `Deadline` | `receipt_summary?` | 执行预算耗尽 |
| `Indeterminate` | `reason, receipt_summary?` | 无法确定效果是否发生，附原因 |

可选摘要无值时省略。CXP 节点保证 `content` 不超过 `output_limit`。`MAX_OUTPUT_LIMIT` 为 8,372,092 字节，按单帧上限扣除摘要上限及最大请求编号下成功回复的 132 字节固定包装计算。

## 回执与回执摘要

CXP 节点结算每次受理的调用时持久保存回执。`ReceiptOutcome` 沿用结局标签及其数据字段，去掉摘要。返回值与效果分别记录。调用方逐条核对效果的句柄与种类是否在保存的环境简述中获准，越界时报告协议错误并将该 CXP 节点视为不可信。

```text
Receipt        = { call_id, handle, method, catalog_digest, outcome: ReceiptOutcome, effects: [EffectEntry], truncated }
ReceiptSummary = { effects: [EffectEntry], truncated }
EffectEntry    = { handle, kind: EffectKind, changes: [Change] }
Change         = { target, action, diff?, diff_truncated, residue }
```

每条变更用 `residue` 标明可逆性，`diff` 缺失时省略。

| 残余 | 含义 | 允许的效果种类 |
| --- | --- | --- |
| `None` | 可逆，已保留所需材料 | `Write` |
| `NotRetained` | 可逆，未保留所需材料 | `Write` |
| `Regenerable` | 可通过重新生成恢复 | `Write` |
| `InternalState` | 私有运行状态改变，不提供逆 | `Write`、`Exec` |
| `External` | 不可逆的外部影响，必须给出非空的 `target` 与 `action` | `Exec`、`Emit` |

摘要至多 16,384 字节，生成摘要不改变原回执，解码超限摘要时直接拒绝。查询回执时，按最长请求编号将回复连同包装限制在一帧内。调用身份、操作、目录摘要与结局原样保留，这些字段本身须能装入一帧。

两者超限时均先裁剪 `diff`，按变更顺序保留，首个放不下的差异按 UTF-8 字符边界取前缀，后续差异省略。去掉全部差异仍超限时，按序保留能放下的效果条目与变更项前缀。裁剪后置 `truncated = true`，差异截短或移除时对应变更置 `diff_truncated = true`。调用方可按同一调用身份查询摘要省略的内容，回执本身截去的部分无法取回。

## 调用记录与围栏

CXP 节点按 `call_id` 串行处理受理登记、围栏与结算，永久保存身份、状态与结局种类。查询回复的 `lookup` 用 `kind` 区分。

| 查询前状态 | CXP 节点的动作 | 查询结果 |
| --- | --- | --- |
| 无记录 | 回复前持久登记围栏，进入 `Fenced`，阻止仍在传输中的同身份调用 | `NeverExecuted` |
| `Fenced` | 保持围栏 | `NeverExecuted` |
| `Pending` | 执行结束后保存回执，进入 `Settled` | `Pending` |
| `Settled` | 从结算起按本地时钟计时，保留期满清理明细并进入 `Expired` | `Settled { receipt }` |
| `Expired` | 保留结局种类 | `Expired { outcome }` |

CXP 节点重启后在响应任何握手前结算全部遗留的 `Pending` 记录。无法确认效果是否发生的调用结算为 `Indeterminate` 并写明原因。

## 结算期限与对账

CXP 节点幂等处理取消，目标不存在或已结束时也回复 `cancel_ok`，该回复只确认取消请求。连接断开时，该连接上尚未进入最终提交临界区的在途调用按取消处理。预算耗尽时 CXP 节点自行中止活动并进入安全状态。自预算耗尽、收到取消或断连中最早的事件起，CXP 节点须在声明的结算宽限内结束内部活动（含最终提交临界区）并结算，声明值包含最坏情况所需余量。

调用方用单调时钟为每个在途调用计算唯一的结算期限 `T + settle_grace_ms`。`T` 取执行截止时刻、发出取消和发现断连三者中的最早时刻。正常回复、重连、身份核对和查询共用这个期限。断连后调用方重连原实例，按同一身份查询，不重发调用。

| 调用方取得的结果 | 处理 |
| --- | --- |
| `execute_result` | 采用返回的结局、数据与摘要 |
| `NeverExecuted` | 确定未执行，记为 `Failed`，错误码为 `not_executed` |
| `Pending` | 期限内重查 |
| `Settled` | 采用回执中的结局与数据，按摘要裁剪规则取得效果 |
| `Expired` | 采用结局种类，返回数据与效果均不可取 |
| 到期仍未结算，包括无回复、仍在执行、无法连接或实例身份不同 | 本地判定为 `Indeterminate` |

## 保证

| 保证 | 适用范围 | 成立条件 |
| --- | --- | --- |
| 严格零重放，确认未执行后不会迟到执行 | 同一 CXP 节点实例上的同一调用身份 | 调用记录与围栏持久有效 |
| 执行所用目录与调用方一致 | 已受理的操作 | CXP 节点按当前目录与授权核对摘要 |
| 调用方在有限时间内得到结论 | 每个在途调用 | 全部等待与对账共用结算期限，超时允许不确定结局 |
