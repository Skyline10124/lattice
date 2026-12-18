---
status: active
---

# IM 网关

> 类型：架构合同
> 上位依据：[项目宪章](../governance/charter.md)、[工程规范](../development/engineering.md)
> 决策记录：[ADR 0011](../adr/0011-im-gateway-inside-backend.md)、[ADR 0013](../adr/0013-user-image-input.md)、[ADR 0014](../adr/0014-model-context-domain.md)

本合同规定本地后台进程内的 [IM 网关](../reference/glossary.md)：宿主怎样托管与重新挂载它，平台凭据怎样存放，`lattice im` 怎样管理它，以及它怎样把外部消息平台的私聊文本、图片、贴纸与相册接入会话，并维护[台账](../reference/glossary.md)、恢复未完成的轮次、流式反馈与回复。当前支持的平台是 Telegram。

## 概念

| 概念 | 含义 | 状态持有者 | 生命周期 |
| --- | --- | --- | --- |
| 托管组件槽位 | 后台按组件名（`"im"`）维护的挂载状态、运行实例与重新挂载协调 | `lattice-server` | 后台就绪后完成初始挂载；运行期响应 IPC 或配置变化重新挂载；停机时统一收尾 |
| IM 网关实例 | 读取配置与凭据后构造、打开台账后进入运行的平台接入循环 | `lattice-im` | 构造阶段只读本地文件；初始化阶段打开并校验台账，不访问网络；运行阶段轮询、收集相册、下载、恢复与回复；收到停止信号时排空全部子任务后退出 |
| IM 配置目录监视 | 对 `<config_dir>/im` 目录的 `inotify` 监视 | `lattice-daemon` | 每次成功准备目录时重建；目录被删除或移走后失效，下次重新挂载时恢复 |
| IM 配置文件 | `<config_dir>/im/config.toml`：平台启用表、发送者白名单、默认工作区、默认 agent 和可选的 CXP 节点名单 | 用户维护，网关只读 | 构造实例时读取并校验，实例运行期间不变 |
| 平台凭据存储 | `<config_dir>/im/auth.json`，保存各平台访问密钥 | `lattice-server` | 按需读取；更新时串行写入并原子替换 |
| 身份键 | 带小写平台前缀的发送者、对话与入站事件标识（如 `tg:12345`） | `lattice-im` | 平台原始标识在平台边界转换，贯穿授权、相册、绑定、台账与草稿 |
| 相册收集器 | 每个对话当前开放的相册缓冲与近期已闭合的相册标识 | `lattice-im` | 只在当前实例内存中；收集期间不确认平台更新，闭合后入队 |
| 台账 | `<state-root>/lattice/im/ledger`（`version == 3`）：对话当前绑定的会话、私聊时区偏好（规范 IANA 时区名），以及入站事件的相位（`Registered`、`Accepted`、`Merged`、`DeliveredTurn`、`DeliveredReset`） | `lattice-im` | 初始化时打开并清理过期条目，版本不符或损坏时拒绝打开且不覆盖；运行中每次状态变化原子落盘 |
| 平台确认游标 | 已接收更新与连续已确认前缀 | `lattice-im` | 只在当前实例内存中；新实例从头拉取，由台账与内存去重吸收重投 |
| 活跃草稿与反馈状态 | 当前实例提交的在途轮次、单对话的草稿与 `typing` 节流 | `lattice-im` | 只在当前实例内存中；重新挂载或重启后，旧轮次不再推送草稿或 `typing` |

## 组件与职责

| 组件 | 持有的状态 | 执行的规则 | 对外接口 |
| --- | --- | --- | --- |
| 组件托管器（`lattice-server`） | 已注册组件的运行句柄、公开状态（`Disabled` / `Mounted` / `Unmounted`）与重新挂载队列 | 初始挂载与合并重新挂载；旧实例退出后才启动新实例；配置无效时保留存活的旧实例；挂载、存储查询与升级串行；隔离组件的错误与 panic；停机时统一收尾 | 组件注册与重新挂载句柄；IPC `ImAuthSet`、`ImAuthRemove`、`ImAuthStatus`、`ImReload`、`ImLedgerFormat`、`UpgradeImLedger`；`DaemonStatus.components` |
| IM 组件宿主（`lattice-daemon`） | 状态布局、启动期 `HOME` 与配置目录监视 | 准备私有配置目录；只在 `config.toml` 写完或移入时请求重新挂载；把网关的构造、初始化、运行与台账升级接到组件托管器 | 向 `lattice_server::serve` 注册 `"im"` 组件 |
| 平台凭据存储（`lattice-server`） | `ImAuthStore` 与零化的密钥包装 | 核验目录与文件权限，严格解析，串行写入；错误不回显秘密 | `ImAuthStore` 的读取、状态、写入与删除 |
| CLI（`lattice-cli`） | 无持久状态 | `lattice im` 命令组与 `lattice daemon status` 的组件区块；凭据只从无回显终端或标准输入读取 | 见下文命令表 |
| 配置读取（`lattice-im`） | 已校验的平台配置 | 只读读取配置与凭据，给出未启用、缺凭据、配置违规或就绪四种结果；不启动任务、不联网、不碰台账 | `prepare_im_gateway` |
| 台账（`lattice-im`） | 绑定、私聊时区偏好与入站事件相位 | 严格读取与原子落盘；格式查询与带副本的升级；按重投窗口清理 | `query_ledger_format`、`upgrade_ledger` |
| 相册与媒体（`lattice-im`） | 相册收集器 | 收集与闭合相册；下载前静态快筛、受控下载与文件头核验；按序组装图片与说明文字 | 模块内 |
| 命令与提示（`lattice-im`） | 无持久状态 | 白名单授权、内置命令、不支持媒体与后台拒绝的提示、用量摘要、凭据脱敏 | 模块内 |
| Telegram 客户端（`lattice-im`） | 确认游标与固定连接的 HTTP 客户端 | 解析更新、注册命令菜单、发送 `typing`、草稿与消息，下载文件；固定连接已校验的公网地址，只信任后台启动期根证书，不走代理、不跟随重定向 | 平台接口 `TelegramIo` |
| Markdown 投影（`lattice-im`） | 无持久状态 | 把助手正文投影为 Telegram 富消息的白名单 HTML，并按平台上限切分 | 模块内 |
| 回复与网关主循环（`lattice-im`） | 在途草稿、节流表、相册收集器、在途去重与单对话准入队列 | 初始化、轮询、准入、恢复、流式反馈、最终回复与停机排空 | 网关的初始化与运行入口 |

### 宿主托管、重新挂载与 CLI 接口

1. **配置目录与监视**
   - 后台就绪后，在不阻塞连接接受与停机处理的前提下启动初始挂载；期间到达的重新挂载请求合并排队。
   - 宿主准备 `<config_dir>`（`$HOME/.lattice`）与 `<config_dir>/im`：缺失时以 `0700` 新建；已有路径的属主、类型或权限不符时报告原因、不自动修改，`"im"` 记为 `Unmounted`。
   - 只有 `config.toml` 写完关闭或移入时自动重新挂载；`auth.json`、临时文件、未关闭的写入与删除 `config.toml` 都不触发。
   - `<config_dir>/im` 被删除或移走后监视失效，目录不自动重建；之后执行 `lattice im reload` 或 `lattice im auth set|remove` 时重建目录并恢复监视。
2. **重新挂载**
   - 每次挂载先准备目录，再只读构造网关。
   - 构造结果为配置无效、而旧实例仍在运行时，保留旧实例，状态记为 `Mounted` 并附配置错误，回执为 `UsingPreviousConfiguration`；没有存活实例时为 `Unmounted`。
   - 构造结果为未启用、缺凭据或新实例，而旧实例在运行时，先停止旧实例并等它退出（限时，超时强制中止），再按新结果处理。新实例先初始化（打开并校验台账，不联网）；初始化失败或 panic 直接记为 `Unmounted`，不经过 `Mounted`；成功后才启动并记为 `Mounted`。
   - 重新挂载期间后台 `epoch` 不变，在途轮次归后台所有、不中断；新实例经台账接手未投递轮次的结局与最终回复。
   - 重新挂载进行中到达的请求合并为下一次重新挂载，共享那一次的回执；台账格式查询与升级与挂载串行执行。
   - 组件在构造、初始化或运行中出错或 panic 时，状态记为 `Unmounted`，原因中不含原始 panic 载荷，后台照常服务；修复后经 `lattice im reload` 重新挂载。
3. **后台停机**
   - 停机开始时阻断新实例启动，正在等待旧实例退出的重新挂载返回 `Stopping`。
   - 在途轮次排空后，在一个共享期限内并行等待全部组件任务退出，超时强制中止。
4. **状态展示与 `lattice im` 命令**
   - `DaemonStatus.components` 按名称排序，只列非 `Disabled` 的组件；`lattice daemon status` 没有这类组件时输出 `组件：无`，否则逐行给出挂载状态与原因。

| 命令 | 行为 | `--json` 输出 | 退出码 |
| --- | --- | --- | --- |
| `lattice im auth set <平台>` | 校验平台名（当前只有 `telegram`，非法值不回显），从无回显终端或标准输入读取密钥并保存，随后重新挂载并输出挂载结果 | `ImAuthSetReply` | 保存成功 `0`；非法平台、密钥或参数 `2`；后台未运行、写入失败或传输错误 `1` |
| `lattice im auth remove <平台>` | 删除该平台凭据并重新挂载 | `ImAuthRemoveReply` | 成功 `0`；非法平台或参数 `2`；后台未运行、写入失败或传输错误 `1` |
| `lattice im auth status` | 逐个平台输出已配置、未配置或无效及原因 | `ImAuthStatus` | 成功 `0`；参数错误 `2`；后台未运行或传输错误 `1` |
| `lattice im reload` | 重新挂载并输出结果；台账版本不符或损坏时不修改台账，结果为 `Unmounted` | `ImMountResult` | `Mounted` 或 `Disabled` 为 `0`；`UsingPreviousConfiguration` 或 `Unmounted` 为 `1`；参数错误 `2` |
| `lattice im reload --upgrade-ledger` | 查询台账格式，有转换链时直接升级，再重新挂载并输出结果，不需要重启后台 | 不支持（与 `--json` 混用退出 `2`） | 升级成功或无需升级且挂载为 `Mounted` / `Disabled` 时 `0`；升级受阻、失败或挂载为其他结果时 `1` |

停机期间已完成保存或删除时，挂载结果为说明未重新挂载原因的 `Unmounted`。

### IM 台账格式升级与迁移

台账沿用与会话库相同的显式迁移原则，见[格式升级](storage.md#格式升级)与 [ADR 0015](../adr/0015-retain-sessions-across-store-format-upgrades.md)：

- **打开时不迁移**：版本不是 `3` 时报 `UnsupportedVersion`（较旧时提示执行 `lattice im reload --upgrade-ledger` 或 `lattice daemon restart`，较新时提示安装最新版本），内容不合法时报 `Corrupt`；两种情况都不覆写原台账。
- **转换登记表**：保留起点为版本 `1`，相邻版本的转换登记在 [`ledger/migrations.rs`](../../crates/lattice-im/src/ledger/migrations.rs)，支持转换或经维护者批准的硬切；当前已登记无损的 `1 -> 2` 与 `2 -> 3`，保留全部绑定与入站条目。
- **格式查询**只读：台账不存在时返回 `NotInitialized`，不创建目录；目录中已有与副本同名的条目时返回 `BackupExists`；同时列出其他版本的旧副本。
- **升级**：先停止当前 IM 实例；在同目录保存 `0600` 副本 `ledger.v<原版本>.bak`；按转换链转换并严格校验后原子替换；成功后清理更早的副本，并在后台未停机时重新挂载 `"im"`。替换结果不确定时重新读取核实，报告已升级、未升级或结果未知；三种情况都保留全部副本，结果未知计入 `DaemonStatus.unconfirmed_operations`。
- **入口**：`lattice daemon restart` 与 `install` 分别检查并升级会话库与 IM 台账，互不阻断，见[后台服务命令](session/operations.md#后台服务命令)；只处理台账时用 `lattice im reload --upgrade-ledger`，不需要重启后台。

### 配置与凭据核验

构造网关时按以下顺序只读检查本地文件：

```text
读取 <config_dir>/im/config.toml:
    if 配置目录、im/ 或 config.toml 不存在:
        return Disabled
    if 属主不符、是符号链接、不是普通文件、权限含组或其他用户位、超过大小上限、不是合法 UTF-8 或 TOML:
        return InvalidConfiguration
    if 顶层含 [telegram] 之外的表，或 [telegram] 含未知字段:
        return InvalidConfiguration
    if 没有 [telegram] 表:
        return Disabled
    核验 [telegram]:
        allowed_senders: 整数数组（可以为空，空数组拒绝全部发送者）
        workspace: 绝对路径，规范化后必须是真实目录
        agent: 合法的 Agent 名（构造时不检查 profile 是否存在）
        nodes: 可选的字符串数组
        任一项不满足 -> return InvalidConfiguration
    读取 <config_dir>/im/auth.json 中的 telegram 凭据:
        没有凭据   -> return Unavailable
        读取出错   -> return InvalidConfiguration
        读到凭据   -> return Prepared
```

新话题创建会话时，网关把 `[telegram].nodes` 原样传给 `configure(New)` 的 `node_names`，由后台检查名单。省略时使用 [`nodes.toml` 的 `default`](cxp/gateway.md#默认名单)，空数组表示不用节点。已有会话沿用保存的名单。

`im/auth.json` 的结构为 `{"version": 1, "platforms": {"telegram": "<密钥>"}}`：

- 读取时目录或文件不存在返回空结果，不创建任何路径；写入时缺失的目录以 `0700` 创建，已有目录只核验不修改，凭据文件以 `0600` 原子替换。
- 解析拒绝未知字段、重复平台键、尾随内容与其他版本号；密钥为 1 到 16,384 字节且不含控制字符；所有错误都不回显输入或文件内容。

### 授权与内置命令

- **授权**：只处理私聊中、发送者在 `allowed_senders` 里的消息。其他消息不下载、不写台账、不建会话、不回复，收到即确认。
- **入站消息**：

| 入站消息 | 处理 |
| --- | --- |
| 纯文本 | 先匹配内置命令，未命中的作为一条文本用户消息排入该对话的准入队列 |
| 压缩图片 | 取最高分辨率的一张与可选说明文字；无相册标识时作为单图排队，有相册标识时进入相册收集 |
| 贴纸 | 静态贴纸取原图；动态或视频贴纸取静态缩略图；都附一段说明它是贴纸的文字，再按单图处理。动态或视频贴纸没有缩略图时不下载、不写台账，回复无法提交的原因 |
| 未压缩的图片文档（PNG、JPEG、WebP、GIF） | 与压缩图片相同；被平台转码为视频的动图不算 |
| 其他媒体或空消息 | 不下载、不写台账，回复只支持文本、图片与贴纸；属于相册时，在相册闭合后整组回复一次 |

- **命令识别**：内置命令只对纯文本匹配，图片与相册的说明文字即使写成 `/new` 也作为说明文字提交。`/new`、`/cancel`、`/status`、`/usage`、`/help` 须整条文本精确匹配；`/timezone` 可不带参数（查询）或带单个参数（规范 IANA 时区名或 `clear`）；`/start` 可以带参数且参数被忽略。其他斜杠文本作为普通消息提交给模型。

| 命令 | 写台账 | 行为 |
| --- | --- | --- |
| `/help`、`/start` | 否 | 回复内置命令说明，不建会话、不改绑定 |
| `/new` | 是（`DeliveredReset`） | 按对话队列顺序，在同一次台账写入中清除该对话的会话绑定并登记本事件，保留该对话的时区偏好；旧会话的在途轮次照常收尾 |
| `/timezone` | 设置或清除时写（`DeliveredReset`）；查询与非法参数不写 | 按对话队列顺序查看、设置或清除该对话的规范 IANA 时区偏好（如 `/timezone Asia/Shanghai`、`/timezone clear`），见[上下文时间与时区](session/conversation.md#上下文时间与时区) |
| `/cancel` | 否 | 取消绑定会话当前正在执行的一轮（无论由 IM、CLI 或 TUI 发起），回复已取消、已结束或结果未知；没有进行中的轮时如实回复 |
| `/status` | 否 | 回复绑定会话的身份、执行状态、agent、模型与推理档位；没有绑定时如实回复 |
| `/usage` | 否 | 回复四行用量摘要：轮数、用过的模型、当前路径合计与全会话合计；计数的显示同 [`session usage`](session/operations.md#当前路径的用量查询)，费用按[费用估算](llm/usage.md#费用估算)，缓存命中率同 [statusline](tui/layout.md#statusline) |

`/cancel`、`/status`、`/usage`、`/timezone` 与 `/new` 到达时，若该对话有开放的相册，先闭合它入队。

- **命令菜单同步**：每个网关实例打开台账、进入运行后，在后台任务中把 `/new`、`/cancel`、`/status`、`/usage`、`/timezone`、`/help` 注册为 Telegram 私聊命令菜单（`/start` 不注册）。暂时性错误退避重试直至成功，永久性错误记录告警后停止；同步不阻塞轮询，失败也不影响挂载状态。

## 流程

```mermaid
sequenceDiagram
    participant TG as Telegram Bot API
    participant IM as lattice-im 网关
    participant LG as im/ledger 台账
    participant SV as lattice-server Service

    TG->>IM: getUpdates：私聊文本、图片或相册分片
    IM->>IM: 授权；相册分片暂不确认，满足闭合条件后入队
    IM->>IM: 排入该对话的准入队列
    opt 图片或相册
        IM->>IM: 静态快筛
        IM->>TG: 开始发送 typing
        IM->>TG: 受控下载并核验文件头
    end
    IM->>LG: 原子登记首条 Registered，相册其余分片 Merged（无绑定时写入新会话）
    IM->>TG: 确认全部关联更新
    alt 首次绑定或绑定的草稿会话已不存在
        IM->>SV: configure(New)
    end
    IM->>SV: submit(trigger_channel="im/telegram:<chat_id>", timezone=user?)
    SV-->>IM: InProcessTurn
    IM->>LG: 首条改为 Accepted
    IM->>TG: sendRichMessageDraft（尚无可见正文时推送思考块，带停止按钮）
    loop 轮次执行期间
        SV-->>IM: 助手正文快照
        IM->>TG: sendRichMessageDraft（同一对话每秒至多 1 条；首个含正文的草稿送达后停止 typing）
    end
    SV-->>IM: 结局
    IM->>TG: sendRichMessage（按序发送最终回复的全部分片）
    IM->>LG: 首条改为 DeliveredTurn
```

关键分支：

1. **相册收集与闭合**
   - 已落账的分片静默确认跳过。分片属于该对话近期已闭合的相册时，说明它迟到了：不下载、不写台账，回复它未并入上一轮。
   - 其余分片加入开放缓冲，收集期间不确认平台更新；收集窗口内停机或崩溃时，由 Telegram 重投整组相册。
   - 满足任一条件时按 `update_id` 升序闭合并入队：静默窗口到期（每个新分片重置窗口）；同一对话收到不属于本相册的消息、命令或另一个相册（停止生成事件除外）；收满 Telegram 单相册上限 10 项（不在 8 张处截断，超限相册在下一步整组拒绝一次）。
   - 存在未闭合相册或重投过滤后批次为空时，轮询节流，避免空转。
2. **下载与核验**
   - 下载前先静态快筛：不支持的媒体、张数、单张与总字节、拼接后的说明文字超过[输入与传输限制](session/concurrency.md#输入与传输限制)时，不下载、不写台账、不建草稿会话，确认全部关联更新并回复原因。
   - 快筛通过后开始发送 `typing`，再逐张受控下载：只接受合法的相对文件路径，按剩余额度流式读取，超限立即中断。暂时性错误有限次退避重试；停机时直接退出且不确认平台；重试耗尽或遇到永久性错误时确认并回复下载失败。
   - 下载后核验每张非空、累计字节不超限、文件头是受支持的图片格式；通过后按 `update_id` 升序组装图片，非空说明文字以换行拼接后放在末尾。
3. **落账、提交与拒绝提示**
   - 单条消息登记一条 `Registered`；相册在同一次原子写入中把最小 `update_id` 登记为 `Registered`、其余登记为 `Merged`。落盘后再确认平台。
   - 绑定的会话已不存在时，用台账中的同一会话与轮次身份重新 `configure(New)` 并提交。
   - 同一对话的消息、相册、`/timezone` 与 `/new` 串行得出准入结果，不同对话并行；准入后立即放行队列，观察与回复在子任务中进行。执行期间同一对话的下一条消息被后台以 `Busy` 拒绝时，回复正在忙并提示 `/cancel`。
   - 后台因模型不支持图片、超过本地请求体预算或远端 `HTTP 413` 拒绝时，无论发生在准入、实时轮次还是恢复补发，都回复脱敏原因，并提示减少图片、发送 `/new`，或在终端用 `lattice session context-op` 精简、`lattice session rewind` 退回。
   - 会话库格式版本不符时，按较旧或较新分别提示执行 `lattice daemon restart` 或安装最新版本。
4. **准入结果不明与启动恢复**
   - `configure` 或 `submit` 结果不明时保留 `Registered`，继续持有该对话的准入顺序，按 TurnId 查询找回。
   - 实例启动时为每条遗留 `Registered` 建立该对话的准入屏障，为每条遗留 `Registered` 与 `Accepted` 各自启动恢复任务，然后**立即开始轮询**，所以旧轮次未结束时 `/cancel`、`/status` 等命令与其他对话照常响应。
   - `Registered` 找回到已接受时改为 `Accepted` 并补发最终回复；找回到不存在时回复该消息未被执行并记 `DeliveredTurn`；在途或暂时错误时退避重试。
   - `Accepted` 恢复时等待结局并发送最终回复，不补发草稿与 `typing`。
5. **即时反馈与停止按钮**
   - 合法图片在快筛通过后、纯文本在提交成功后开始发送 `typing`，持续到首个含正文的草稿送达、轮次结束或停机；未授权消息、命令、被拒的媒体与 `Busy` 不发送。`typing` 失败只影响自身，不影响草稿与回复。
   - 轮次进入草稿循环时尚无正文，先推送带停止按钮的思考块（`<tg-thinking>` 占位）。收到停止生成事件时，按对话与草稿找到在途轮次并取消，回复与 `/cancel` 相同；找不到（已收尾或跨实例）时不回复。
6. **Markdown、切分与发送错误**
   - 实时草稿与最终回复（含恢复补发）的助手正文以 Telegram 富消息发送。网关只生成白名单标签的 HTML：GFM 的块与行内样式映射为对应标签，模型文字一律转义，原始 HTML 按文字显示，图片按链接处理而不加载，链接只接受 `http`、`https`、`mailto` 与 `tg`。内置命令、错误与拒绝提示保持纯文本。
   - `Completed` 带 notice 时，把脱敏单行说明按等级以纯文本尾注附在正文后（`［警告：…］`、`［错误：…］` 或 `［…］`）；正文与尾注都为空时回复本轮未输出文本正文。失败或取消时保留末步的助手正文。若正文为空，取末步最后一次非空的停止正文，按相同的富消息规则渲染，并在结局说明前单独附上 `［回复已中断，内容不完整］`。结局说明以脱敏纯文本附在末尾，见[关闭 Step 与 Turn](session/steps.md#关闭-step-与-turn)。
   - 最终回复超过富消息单条上限时，按完整块切分为多条自包含的消息，按序发送全部内容；预算以 [`markdown.rs`](../../crates/lattice-im/src/markdown.rs) 为准。
   - 富消息分片遇 HTTP `400` 时改以纯文本重发该分片；纯文本仍遇 `400` 或遇 `403` 时视为平台拒收，不再重试，首条记 `DeliveredTurn`。已收到 `2xx` 响应头后读体失败时视为已送达，不重发。限流遵守服务端给出的重试时间，其他暂时性错误退避重试。富草稿遇 `400` 时，本轮后续草稿改为纯文本。
7. **确认与收尾**
   - 写台账的事件在落盘后确认，被拒的图片与相册在拒绝时确认，其余事件收到即确认；确认后才释放在途标记，避免重投竞态。确认游标只推进连续已确认的前缀。
   - 收到停止通知时中断轮询、重试与等待，等全部子任务退出后返回；被宿主强制中止时，旧实例滞留的台账写入不会覆盖新实例的数据。子任务 panic 时先排空同代子任务，再交给组件层隔离。

## 状态

```mermaid
stateDiagram-v2
    [*] --> Registered: 文本、单图或相册首条分片原子写入台账（首次同时绑定会话）
    [*] --> Merged: 相册其余分片随首条在同一次原子写入中落账
    [*] --> DeliveredReset: /new 或 /timezone 设置/清除原子更新台账并登记

    Registered --> Accepted: 提交成功，或恢复时查到已接受
    Registered --> DeliveredTurn: 提交被明确拒绝，或恢复时查到不存在并已回复（或平台拒收）
    Accepted --> DeliveredTurn: 最终回复全部发送成功，或平台拒收
    Merged --> [*]: 窗口清理（送达超过 24h + 5m 且关联轮次已不在 Registered/Accepted）
    DeliveredTurn --> [*]: 窗口清理（送达超过 24h + 5m）
    DeliveredReset --> [*]: 窗口清理（送达超过 24h + 5m）
```

台账只保存格式版本、对话到会话的绑定、私聊时区偏好与入站事件记录；用户消息正文、图片字节、说明文字、回复正文、平台密钥、轮询游标与草稿编号都留在台账之外。

## 保证

| 保证 | 适用范围 | 成立条件 |
| --- | --- | --- |
| 配置改坏、台账不兼容或组件崩溃不中断后台会话与已有可用网关 | 全部重新挂载、初始化与组件异常 | 配置无效时保留存活的旧实例；初始化失败直接记为 `Unmounted` 且不修改台账；运行期异常转为 `Unmounted`；旧实例退出前不启动新实例 |
| 台账升级保留绑定与未决条目，保护原文件与副本 | 全部格式查询与升级路径 | 打开时不迁移、不覆写；升级先保存副本，严格校验后才替换 |
| 同一实例内不重复下载、回复或提交 | 同一实例收到的全部入站更新 | 在途去重、先确认后释放在途标记、单对话队列出队复核 |
| 跨实例不重复提交已落账的事件，旧 `/new` 的重投不清掉之后的新绑定 | Telegram 重投窗口（`24h + 5m`）内的文本、核验通过的图片与相册以及 `/new` | 事件先原子落账再确认平台；窗口清理保留终态条目与关联在途轮次的 `Merged` |
| 媒体下载不越界、不留下空草稿会话，停机不丢更新 | 全部图片与相册 | 先快筛，再受控下载并核验，全部通过后才写台账与建会话；收集或下载期间停机不确认平台 |
| 崩溃或重新挂载后不丢失已接受轮次的最终回复，也不阻塞新命令 | 遗留的 `Registered` 与 `Accepted` | 启动时先建立准入屏障再异步恢复并立即轮询；新实例从会话库读取结局补发回复 |
| 机器人凭据与非法平台输入不出现在错误、日志、CLI 回显或回复中 | 凭据存储、CLI 与网关（含文件下载路径） | CLI 本地拒绝非法平台并关闭回显；密钥类型不实现 `Debug` 且释放清零；HTTP 错误先去掉 URL 再脱敏，见[文本脱敏与诊断规整](sanitization.md) |
| 即时反馈与流式草稿不含隐藏推理，同一对话每秒至多 1 条草稿 | 当前实例提交的在途轮次 | 草稿只取纯文本语义段，按对话共享节流 |
| 模型输出只以转义文字进入回复，超限时切分，富消息被拒时降级为纯文本重发 | 草稿、最终回复与恢复补发 | HTML 只由网关按白名单标签生成；超限按块切分；分片遇 `400` 改发纯文本 |
| 命令菜单与 `/help` 同源，同步失败不阻塞收发 | 每次实例启动与重新挂载 | 菜单与命令匹配共用一张命令表；同步在后台任务中进行 |
| 出站请求不走代理、不跟随重定向，只连接已校验的公网地址 | 全部 Bot API 与文件下载请求 | 建立客户端时经 `net-guard` 校验并固定地址，只信任后台启动期根证书 |

## 范围之外

- 会话树、Step 节点、图片内容寻址表 `BLOBS`、调用槽位与会话设置的持久权威由 `lattice-session` 与 `lattice-server` 维护（见[会话与 Turn](session/README.md) 与 [私有存储与持久化](storage.md)）；台账不保存对话正文或图片字节，CLI 与 TUI 可在同一含图会话上直接续发。
- 模型输入模态能力、五种协议含图流式请求编码、本地请求体预算、远端 `HTTP 413` 分类、供应商凭据与用量计费规则由 `lattice-llm` 维护（见[模型接入](llm/README.md)）；`lattice-im` 不直接依赖 `lattice-llm`。
- 工具目录冻结与调用执行由后台的 [`act` 执行器](cxp/executor.md)负责。
- IM 网关不向外部平台发送图片附件回复，也不反向解析入站 Telegram `entities` 为 Markdown，也不处理群组/频道消息及无静态缩略图的动态或视频贴纸、转码为 MP4 的动图、视频、语音、音频与非图片文档；命令菜单仅注册私聊作用域，不注册群组/频道作用域或多语言菜单。
- systemd user service 安装、后台实例单例锁与 TUI 交互分别由 `lattice-cli`、`lattice-server` 与 `lattice-tui` 维护（见 [Crate 职责与依赖边界](crates.md) 与 [TUI 交互与视觉](tui/README.md)）。
