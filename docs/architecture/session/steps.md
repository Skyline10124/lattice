---
status: active
---

# Step 执行与结果保存

> 所属领域：[会话与 Turn](README.md)

## Step 节点与事务序列

Step 节点保存这一步的全部内容：

| 部分 | 内容 |
| --- | --- |
| `progress` | 这一步最后到达的阶段；`Closed` 带结束方式 `end` |
| 尝试 | 按尝试序号排列的各次模型请求：来源（协议与 provider `id`）、用量、用量完整性判定、费用估算与 `progress`，`Ended` 带结束方式与诊断；安排了重试的尝试另有等待时长 |
| 回复 | 完整模型回复；还没有完整回复时为空 |
| 槽位 | 回复中每个工具调用一个，顺序与回复一致：调用的身份、`progress` 与子调用记录，`Terminal` 带结构化工具结果 |
| 推进时间 | 最后一次推进这一步的时间 |

```text
StepEnd = Continue | Finish | Stop { cause }
```

每次推进是一个会话库事务，事务内不等待模型、工具执行器或网络。事务写入到达的阶段，最后一个阶段连同实际结果一起写入，并更新推进时间：

| 事务 | 写入内容 | 之后的状态 |
| --- | --- | --- |
| 接受 | 本轮的 `Input` 节点与图片（仅 `submit`）、配置表中尚无的配置、带 `turn_start` 的预留第 0 步与 TurnId 索引，见[请求接受](acceptance.md#请求接受) | Step `Reserved` |
| 开始请求 | Step 推进到 `Requesting`；新增一次尝试，`Sent` | 等待 provider |
| 尝试停止 | 该尝试推进到 `Ended`，带实际停止原因、诊断与[部分正文](acceptance.md#模型请求与执行预算)；安排重试时同一事务写入等待时长，不再重试时同一事务关闭 Step | 重试或关闭 |
| 登记调用 | 该尝试推进到 `Ended`，结束方式为 `Completed`；写入完整回复；每个调用一个槽位，`Registered`；写入 InvocationId 索引；Step 推进到 `Executing` | `Executing` |
| 调用开始 | 一个槽位推进到 `Started` | 等待执行器返回 |
| 子调用分发或结算 | 在所属槽位追加或补全一条[子调用记录](#子调用记录) | 槽位保持 `Started` |
| 调用返回 | 一个槽位推进到 `Terminal`，带工具结局与载荷 | 下一调用或关闭 Step |
| 关闭 Step | Step 推进到 `Closed`，带实际的结束方式；无工具调用的回复同时写入 `Completed` 与回复；`Continue` 时同一事务预留下一个 Step 并前移当前位置 | 下一 Step 或 Turn 结束 |

停止的尝试必须包含 `partial_text` 字段。旧库升级时为历史停止尝试补入 `null`。

完成的尝试带可选的 `finish_reason`（归一规则见[适配器的职责](../llm/protocols.md#适配器的职责)）：新写入的一定有值，为空只出现在格式升级前保存的历史尝试中。`Completed` 不单独提交，总与登记调用或关闭 Step 在同一事务写入，所以不存在“完整回复已保存、尚未登记也未关闭”的持久状态。

```mermaid
stateDiagram-v2
    [*] --> Reserved: 接受，或上一步以 Continue 关闭
    Reserved --> Requesting: 开始请求
    Reserved --> Closed: 请求前发现取消、deadline 或步骤上限
    Requesting --> Requesting: 可重试失败，下一尝试
    Requesting --> Executing: 回复含工具调用，登记槽位
    Requesting --> Closed: 无工具调用的回复，或停止
    Executing --> Executing: 槽位 Started / Terminal
    Executing --> Closed: 全部槽位 Terminal，或停止分发
    Closed --> [*]: end = Continue / Finish / Stop
```

图中 `Closed` 之前的每个状态，都可能是执行者消失时 Step 停下的位置；Step 此后留在该状态。

不变量：

- 同一 Turn 的 Step 节点序号连续；`submit` 写入的 `Input` 节点紧邻并连向第 0 步。执行这一轮的协调层独占该会话的执行锁，期间没有其他操作向这个会话写入节点。
- 一个 Turn 中，除最后一个 Step 外，每个 Step 都以 `Continue` 关闭，之后有同一事务预留的下一个 Step。
- 一个会话中可改写的节点至多一个，即序号最大、尚未关闭的 Step。

读取校验按这些关系核对节点。未关闭的 Step 是合法状态，校验不把它当作损坏，也不修改它。

## 调用槽位

模型回复含工具调用时，登记事务为每个调用建立槽位并分配 InvocationId，该身份随后贯穿执行、取消与结果保存。登记记录每个调用的地址（会话、Turn、步骤与片段）、方法、不透明的工具身份与规范参数摘要（[ADR 0009](../../adr/0009-remove-legacy-lancet-tool-executor.md#4-会话库升版与存储收敛)），顺序与原回复一致。

同一回复的调用按片段顺序逐个执行，每次只处理最低序号的未返回槽位：

1. 检查取消与本轮 deadline，把该槽位推进到 `Started` 并提交。从这时起，它停下时的结论是 `Indeterminate(NoResult)`。这是“可能已执行”的保守边界：它不证明执行器已开始或外部效果已发生，但越过它之后不能仅凭没有结果推定未执行。
2. 调用 `TurnTools::execute`，把调用、该槽位的[子调用提交接口](#子调用记录)、取消标志与本轮 deadline 一并交给执行器。
3. 执行器返回后，协调层把槽位推进到 `Terminal` 并提交。五种返回都写入结局及其对应的载荷。

每个槽位任何时刻都有一种结局，以及按结局确定形状的载荷：`Terminal` 的槽位保存它们，其他阶段由阶段确定。结局与[模型尝试](acceptance.md#模型请求与执行预算)一样分两维：结局是结束形状，原因放在载荷的 `ToolError` 或 `IndeterminateCause` 里。判定只看槽位到达了哪个阶段，以及执行器返回了什么。

| 结局 | 槽位的阶段 | 判定依据 | 载荷 | 外部效果 |
| --- | --- | --- | --- | --- |
| Succeeded | `Terminal` | 执行器返回成功与 JSON 值 | 完整 JSON 值；超过保存上限时只存摘要与长度 | 可能已发生 |
| Failed | `Terminal` | 执行器返回 `ToolError` | 结构化 `ToolError { code, message }`，原样保存 | 可能已发生 |
| Cancelled | `Terminal` | 执行器确认调用已取消 | 无 | 可能已发生 |
| Deadline | `Terminal` | 执行器确认调用已超时 | 无 | 可能已发生 |
| NotExecuted | `Registered` | 调用尚未交给执行器；Step 在它开始之前停止时，它一直停在这里 | 无 | 保证没有 |
| Indeterminate | `Started` 或 `Terminal` | 越过 `Started` 后没有取得确定结果 | `IndeterminateCause`，见下文 | 未知 |

`IndeterminateCause` 有两种取值。

- `NoResult` 表示槽位停在 `Started`。例如，提交开始后、交给执行器前发现取消或超时，或执行器返回前进程退出。
- `Reported`：执行器报告结果不确定。

NotExecuted 不带原因。停止原因沿 Turn → Step → 槽位的嵌套只从下往上传：为什么停只在 Step 的 `end.cause` 中记录一次，不抄到每个未执行的槽位，见[执行中 Step 的停止原因](#执行中-step-的停止原因)。

Succeeded 与 Failed 允许继续下一调用。Cancelled、Deadline 与 `Indeterminate(Reported)` 停止后续分发，之后的槽位留在 `Registered`，结果为 NotExecuted。所以一个槽位越过 `Registered` 时，它之前的槽位都已返回 Succeeded 或 Failed。批次控制只由有序的槽位结果得出，执行者在哪个时刻消失不改变 Turn 结局。

载荷还遵循：

- Succeeded 载荷的规范 JSON 超过[保存上限](concurrency.md#输入与传输限制)时，不保存正文、不截断，保留摘要与长度，ToolResult 标明内容不可用（`OutputTooLarge`）；结局仍为 Succeeded。需要大输出的 Tool 通过自身接口提供分页、游标或摘要。
- 发给模型的结果文字不存储，按[工具结果投影](conversation.md#工具结果投影)生成。槽位本身的载荷按以下规则投影。Failed 投影为 `{"error":{"code":...,"message":...}}`，`message` 按字符边界裁剪到同一保存上限之内，模型可据此修正参数；Cancelled 和 Deadline 分别投影为 `{"outcome":"cancelled"}` 和 `{"outcome":"deadline"}`。NotExecuted 投影为 `{"outcome":"not_executed"}`，Indeterminate 投影为 `{"outcome":"indeterminate","cause":"no_result"}` 或 `{"outcome":"indeterminate","cause":"reported"}`。provider 的错误标记（Anthropic `is_error`、Gemini `error`）只用于 Failed。

停止与收尾的写入：

- 停止分发或关闭 Step 时不为槽位补写。没有返回的槽位，结果由所在阶段确定：`Registered` 为 NotExecuted，`Started` 为 `Indeterminate(NoResult)`。已返回的结果保持原值，不伪造成功输出，也不依据缺少结果推定文件未改变。
- 执行器返回后，写入这一结果属于必要收尾，不受 Turn deadline 约束。写入失败按[事务失败](concurrency.md#事务与一致性)处理，后续调用不分发。

## 子调用记录

一次工具调用期间发出的[子调用](../../reference/glossary.md)归所属槽位所有。它没有自己的 InvocationId，不进入 InvocationId 索引，ContextOp 不能指向它。

协调层提供绑定到当前 `Started` 槽位的 `Subcalls` 接口。`dispatch` 追加 `Dispatched` 记录并返回序号，`settle` 按序号补全为 `Settled`。两者都在记录持久提交、通知观察者后才返回成功。每次提交都触发所属 Step 条目的整条重推，慢观察者可合并中间版本。

两次写入都属于必要收尾，不受取消标志或 Turn deadline 约束。提交失败时，协调层向执行器返回错误，按[事务失败](concurrency.md#事务与一致性)结束本轮，不再分发后续调用。

会话库在[子调用表](README.md#表读取范围与-rewind)中按序号逐条保存记录。分发和结算各提交一次，每次只需读取所属槽位的末条记录。子调用记录与 Step、会话的更新时间在同一事务提交，时间戳未变化时也提交记录。读取步骤、轮次详情、历史条目或有效模型上下文时，在同一读事务中按序号取回记录。

| 阶段 | 写入内容 |
| --- | --- |
| `Dispatched` | 序号、节点名、句柄、方法、参数规范 JSON 的完整字节数，以及最多 1,024 字节的参数预览（在 UTF-8 字符边界截断） |
| `Settled` | 在原记录上补入结局与外部效果摘要。成功时记返回内容字节数，失败时记 `ToolError`，回执过期时相应数据不可取。其余结局为取消、超时或不确定 |

有子调用记录时，外部效果以记录为准。摘要完整时，记录列出全部效果，确定未执行时列表为空。摘要截断时只列出保留的条目，摘要不可取时没有条目。每个条目保存句柄、类型和变更列表，每项变更保存目标、动作和残留状态。

会话库只允许在 `Started` 槽位追加记录或结算最后一条尚未结算的记录。提交违反以下条件时拒绝写入，读取时发现违反则按存储损坏处理。

1. `Registered` 槽位没有子调用记录。
2. 序号从 0 起连续，除最后一条外都已结算。
3. 槽位达到 `Terminal` 且结局不是 Indeterminate 时，全部子调用都已结算。

## 关闭 Step 与 Turn

全部槽位已返回，或协调层决定停止后，协调层在一个事务中把 Step 推进到 `Closed`，带上实际的结束方式：

- `Continue`：继续请求模型。同一事务预留下一个 Step，并把当前位置前移到它。
- `Finish`：provider 正常收尾且回复无工具调用；完整回复与结束原因照常保存，是否完成由读取时的规则判定。
- `Stop { cause }`：因取消、错误、调用效果不确定（`InvocationIndeterminate`）、Deadline 或步骤上限停止。`cause` 是实际导致停止的原因：
  - 没有完整回复、因某次尝试不再重试而停止：取该尝试的原因。
  - 没有完整回复、在尝试之前或重试等待中收到取消或 deadline 已到：取 Cancelled 或 Deadline，不开始新尝试，也不沿用先前尝试的原因。
  - 有完整回复、执行调用期间停止：按[执行中 Step 的停止原因](#执行中-step-的停止原因)推导。
  - 预留的 Step 的序号达到模型步骤上限：步骤上限，不开始请求。

Step 没有到达 `Closed` 时，它的结束方式是所在阶段的结论：`Stop`，原因为 ProcessExit 或由槽位结果推出。

以 `Finish` 或 `Stop` 关闭的 Step 是 Turn 的最后一个 Step，Turn 随它关闭，不另写记录。会话库从最后一个 Step 的结束方式、最后一次完成尝试的 `finish_reason`、回复内容与步骤序号，在读取时推导这一轮的结局与 notice，不另存。最后一个 Step 尚未关闭时，用它所在阶段的结论。

以 `Finish` 关闭的最后一步按下表从上到下匹配，原因优先于内容形状：

| 优先级 | 情况与原因类别 | 正文 | 结局 | notice 等级 |
| --- | --- | --- | --- | --- |
| 1 | `content_filter` 或 `refusal` | 任意 | `Failed` | `Error` |
| 2 | `length` 或 `context_window_exceeded` | 无 | `Failed` | `Error` |
| 2 | `length` 或 `context_window_exceeded` | 有 | `Completed` | `Warn` |
| 3 | `incomplete`、`other`，或 `tool_calls` 但没有调用 | 无 | `Failed` | `Error` |
| 3 | `incomplete`、`other`，或 `tool_calls` 但没有调用 | 有 | `Completed` | `Warn` |
| 4 | 只有 reasoning | 无 | `Failed` | `Error` |
| 5 | 第 0 步空回复 | 无 | `Failed` | `Error` |
| — | 工具结果之后的空回复：步骤序号大于 0，原因为 `stop` 或历史尝试的空值 | 无 | `Completed` | 无 |
| — | 正常完成：原因为 `stop` 或历史尝试的空值 | 有 | `Completed` | 无 |

“正文”指存在非空的文字片段，不裁剪空白；reasoning 按片段存在与否判定，空推理文本也算。两者都不存在时视为空回复。各类 notice 的文字由代码定义，见 [`close.rs`](../../../crates/lattice-session/src/store/close.rs)。

- **`Stop` 的结局与 notice。** `Stop { cause: Cancelled }` 得到 `Cancelled + Info`，其他 `Stop` 得到 `Failed + Error`。`ProviderError` 的 notice 取产生该原因的那次尝试的诊断，经脱敏；HTTP 错误的诊断是一行文字：状态码，加上从 Anthropic、OpenAI、Gemini 错误信封解析出的类型或代码与消息（如 `HTTP 429 rate_limit_exceeded: …`），有建议等待时在末尾注明，超长截断；provider 请求 ID 只写日志。其他原因使用按原因固定的文案。已被重试取代的失败尝试不作为结局 notice 的来源。
- **等级。** `level` 取 Info、Warn 或 Error，由后端给出，前端按它呈现，不从其他字段推断。`Warn` 也用于[重试提示](acceptance.md#模型请求与执行预算)。
- **公开投影。** 读取投影为 `TurnSummary { outcome, notice, progress }`，`progress` 取最后一个 Step 的 `progress`，读者据此解读 `outcome`：
  - `Closed`：这一轮已经结束，`outcome` 是最终结局。
  - 未关闭，后台持有这一轮的 Owner：仍在执行，`outcome` 只说明此刻停下会得到什么，前端按进行中显示。
  - 未关闭，没有 Owner：执行者已消失，`outcome` 就是它的结局，见[执行者消失后的 Turn](recovery.md#执行者消失后的-turn)。
- **一处得出。** notice 每次读取用同一规则从节点得出，最后一个 Step 条目的 `TurnSummary` 带同一对象；实时观察与重新打开会话读取同一份说明。Step 节点保留各次尝试与 `end` 的原因，随视图、历史查询和 `session turn` 提供，供诊断使用；前端的对话显示只依据 `TurnSummary` 与 notice，不从 `end` 或尝试的原因推导。
- **时间。** Turn 的结束时间是最后一个 Step 关闭时的推进时间；未关闭时，最后一个 Step 的推进时间说明它最后一次有进展是什么时候。

**用量汇总。** Turn、当前路径与全会话的用量都由各次尝试汇总得出，读取时计算，不补写旧尝试：

- 每次尝试保存五项可选计数（输入、缓存读、缓存写、输出与其中的推理）、用量完整性判定（`usage_kind`，见[用量与价格表的比对](../llm/usage.md#用量与价格表的比对)）与可选的费用估算 `{ usd, exact }`。开始请求时判定为 `partial`、费用未知，请求结束时与实际进度同事务写入请求网关的结果；停在 `Sent` 的尝试保持 `partial` 与未知费用。
- 汇总带 `attempts` 与 `partial_attempts`。五项计数各有 `known`（已报告计数的小计）、`complete` 与 `overflowed`：`complete` 表示没有未报告的尝试且未溢出，与该项有没有单价无关。费用汇总有 `known`、`unknown_attempts` 与 `overflowed`。有尝试而某项全未知时小计为 null，明确的零保留为 0；没有尝试时各项小计为 0，费用为 `{usd:0, exact:true}`，由 `attempts=0` 区别于未知。`Sent` 计入尝试，`Reserved` 没有尝试。
- 整体 `kind` 仅在 `partial_attempts=0` 且所有项都未溢出时为 `complete`，否则为 `partial`；某项未报告本身不决定 `kind`。溢出的小计饱和到该类型的最大有限值并设置溢出标记。费用合计规则见[费用估算](../llm/usage.md#费用估算)。

关闭 Step 只写会话库。会话库事务提供本库的原子提交，已发生的工作区外部效果不在事务内回滚。

### 执行中 Step 的停止原因

停在 `Executing` 的 Step，结束方式是 `Stop { cause }`，`cause` 由槽位结果和外部停止共同决定。外部停止是协调层在两次分发之间发现的取消或 deadline，只随关闭事务写入；Step 仍在 `Executing` 时没有外部停止，按 ProcessExit 计。推导顺序：

1. 按片段顺序找第一个停止批次的终态。Cancelled 得到 `Cancelled`，Deadline 得到 `Deadline`，`Indeterminate(Reported)` 得到 `InvocationIndeterminate { invocation_id }`。
2. 找不到时，取外部停止：`Cancelled`、`Deadline` 或 `ProcessExit`。NotExecuted 与 `Indeterminate(NoResult)` 自身不带原因，由这一步说明它们为什么停下。
3. 所有槽位都返回 Succeeded 或 Failed 时，`Stop` 的原因只能是 ProcessExit；正常情况下关闭事务以 `Continue` 关闭该 Step。这时发现的取消、Deadline 或步骤上限，先以 `Continue` 关闭该 Step，再把同一事务预留的下一个 Step 以 `Stop { cause }` 关闭。

关闭事务、读取 `Executing` 的 Step 和会话库校验共用这条规则。关闭时据此写入 `cause`，读取时据此推导结论，校验时据此核对槽位与已保存的结束方式。

如果停止批次的终态已经提交，进程在 Step 关闭前退出，重新打开后仍能从槽位得出同一停止原因。如果只有外部停止且关闭事务尚未提交，重新打开后只能得出 ProcessExit。
