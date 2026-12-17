# 文档索引

本页按主题列出文档入口。文档的位置与写法见[文档写作](governance/writing.md)。

## 项目入口

- [项目介绍与快速开始](../README.md)：安装、配置与运行。
- [Agent 工作指引](../AGENTS.md)：阅读顺序、推进任务与汇报方式。
- [使用说明](usage.md)：按任务列出的常用命令。

## 治理

- [项目宪章](governance/charter.md)：角色、规则怎样生效，以及 Agent 的工作原则。
- [Agent 身份与权限](governance/agent-permissions.md)：bot 身份，Agent 与维护者各自执行的操作，安全边界与委派。
- [Git 与 GitHub](governance/git-operations.md)：操作流程，以及提交、Issue、PR 与评论的格式模板。
- [文档写作](governance/writing.md)：文档位置、语言与状态、写法，以及架构合同与 ADR 的模板。

## 架构

- [宿主平台](architecture/platform.md)：Linux 宿主支持范围。
- [Crate 职责与依赖边界](architecture/crates.md)：`lattice-cxp`、`lattice-cxp-gateway`、`lattice-act`、`lattice-ipc`、`lattice-local`、`lattice-server`、`lattice-im`、`lattice-redact` 与 `lattice-daemon` 的职责切分、展示类型转换、直接依赖、独占消费与普通闭包依赖门禁及线上形状快照门禁。
- [文本脱敏与诊断规整](architecture/sanitization.md)：统一文本脱敏引擎 `lattice-redact` 的已知凭据单遍重叠区间并集替换、7 条确定性 JSON 安全形状规则、单行截断规整与各消费侧策略。
- [私有存储与持久化](architecture/storage.md)：全局 redb 会话库、IM 台账、后台单例、锁序与持久性边界。
- [会话与 Turn](architecture/session/README.md)：会话树、Step/Turn 与调用槽位、显式配置、会话设置与草稿会话、提交、会话视图与按轮分页、退回分叉及执行者消失后的结局。
- [上下文交换协议](architecture/cxp/README.md)：CXP 节点与调用方的线格式、目录校验、操作调用、回执与对账，[CXP 网关](architecture/cxp/gateway.md)的默认名单与开轮核对，以及 `lattice-act` 的说明渲染、脚本执行和进程约束。
- [模型接入](architecture/llm/README.md)：协议适配器、provider 配置与 features、模型引用与元数据、推理档位、用量与费用估算、凭据、Sign in with ChatGPT 与 Vertex AI OAuth。
- [TUI 交互与视觉](architecture/tui/README.md)：持久对话与临时文字、输入和后台接线、模型与推理档位的选择、重连与取消、工具显示、键位、布局与配色。
- [IM 网关](architecture/im.md)：守护进程内置组件托管与两阶段重新挂载、`inotify` 配置重载、`lattice im` 凭据与重载/台账升级命令、Telegram 私聊文本、单图与相册接入、台账相位、版本迁移与并行恢复、思考块与流式草稿、富消息回复与切分。

## 开发与验证

- [协作编码工作流](development/workflow.md)：ADR 定案后 Supervisor、Leader 与 Worker 的角色分工、流转、把关标准与上下文隔离。
- [工程规范](development/engineering.md)：设计中的归属、代码可读性、测试判定、TDD 与验证范围。
- [测试工程](development/testing.md)：测试层、harness 的原则、场景的共同规则、构建与运行、失败证据与发布门禁。

## 参考资料

- [领域术语](reference/glossary.md)：项目唯一术语表，保留英文名称、中文定义、易混淆称呼及合同章节入口。
- [Cassette Futurism 配色资产](reference/cassette-futurism-palette.md)：完整色表、色阶语义与配色示例；TUI 实际用色见其合同。
- [Agent 辅助资料](agents/)：任务系统、标签映射与领域文档读取资料。

## 决策与历史

- [ADR 0001](adr/0001-workspace-vcs-replaces-guest-git-promotion.md)：Workspace VCS 替代 guest Git 提升的历史设计，已取代。
- [ADR 0002](adr/0002-turn-scoped-msb-workspace.md)：回合级 Microsandbox 工作区镜像的历史设计，已取代。
- [ADR 0003](adr/0003-lancet-operates-directly-on-local-workspace.md)：LANCET 直接操作本地工作区的理由与取舍，已由 ADR 0009 取代。
- [ADR 0004](adr/0004-build-closed-wasm-tool-catalog.md)：构建期封闭的 WASM 工具目录，已由 ADR 0009 取代。
- [ADR 0005](adr/0005-durable-turn-invocation-and-private-git-stores.md)：持久化 Turn、Invocation 身份与私有 Git 存储；会话/调用存储与文件 Rewind 等部分由 ADR 0006 取代，Git 内核、工作区历史库与工作区锁等部分由 ADR 0009 取代，不透明回放材料的来源粒度由 ADR 0010 修订，项目键哈希绑定由 ADR 0012 改为规范项目路径，crate 依赖图由 ADR 0011 改由依赖边界合同维护。
- [ADR 0006](adr/0006-tree-session-and-global-redb-store.md)：tree-session、全局 redb 会话库、调用槽位与快照观察，取消文件 Rewind 和 Turn checkpoint；三层记录与自动关闭等部分由 ADR 0007 取代，观察与订阅、按 `--turn-id` 找回等部分由 ADR 0008 取代，工作区历史库、Cell 证据与操作员查询等部分由 ADR 0009 取代，当前 agent 的判定由 ADR 0010 取代，首次提交创建会话由 ADR 0012 取代，旧数据不保留、不迁移由 ADR 0015 修订。
- [ADR 0007](adr/0007-session-tree-as-single-authority.md)：会话树作为会话事实的唯一权威，Step 预留、由 `progress` 给出结论，取消自动关闭；读取时的交付方式由 ADR 0008 取代，槽位结论的 `evidence` 字段由 ADR 0009 移除，草稿会话允许删除由 ADR 0012 修订，接受时事实记在 `UserMessage` 节点由 ADR 0014 拆分为 `Node::Input` 与 `Step 0` 的 `TurnStartMeta`。
- [ADR 0008](adr/0008-backend-api-commands-view-queries.md)：本地后台 API 分为命令、视图与查询，按会话推送以节点为单位的对话条目，按轮分页，请求身份由客户端生成，`submit` 只接受新请求；`audit` 查询由 ADR 0009 移除，由客户端读取配置与凭据的规则由 ADR 0010 取代，`submit` 区分 `New`/`Existing` 由 ADR 0012 移入 `configure`，前端启动后台由 ADR 0011 取消，以 `UserMessage` 为分页边界与轮次序号计数依据及前端排队状态由 ADR 0014 修订。
- [ADR 0009](adr/0009-remove-legacy-lancet-tool-executor.md)：从本仓库整体剥离旧 LANCET、WASM 工具链、工作区历史库与审计/操作员接口，工具执行收窄为单一窄接口 `ToolExecutor`（进行中调用的 `deadline` 由执行器负责），身份与规范 JSON 原语归入 `lattice-conversation`；保留的 `ProjectStoreKey` 由 ADR 0012 改为规范项目路径。
- [ADR 0010](adr/0010-protocol-adapters-and-configured-providers.md)：模型接入按协议适配，provider 改为配置，厂商差异用 features 表达；模型写作 `<provider>/<model>`，元数据取自 models.dev，新增推理强度、用量细分与缓存、Responses、Interactions、Sign in with ChatGPT，配置与凭据由后台读取、key 保存在 `auth.json`，会话持有 profile 副本（其中 `[lancet]` 外部策略部分由 ADR 0009 移除），以及 TUI 的 `/model` 与 `/effort`；profile 副本与选择随提交生效的规则由 ADR 0012 取代，后台继承前端环境由 ADR 0011 改为由 systemd unit 提供。
- [ADR 0011](adr/0011-im-gateway-inside-backend.md)：IM 网关作为本地后台进程内的可选组件，首个平台为 Telegram 私聊；后台改为 systemd user service 托管的 `lattice-daemon`，前端不再启动后台，`lattice-api` 拆为 `lattice-ipc`、`lattice-local` 与 `lattice-server`，停机有排空上限与各段上限；IM 的配置与凭据修改后重新挂载生效，不重启后台；Telegram 私聊仅限纯文本与台账无合并相位的范围由 ADR 0013 扩展为支持单图与相册输入及台账 v2 `Merged` 相位，前端安全依赖白名单由 ADR 0014 补充 `lattice-context`；`daemon` 生命周期子命令（新增 `start`/`restart` 且 `install` 改用 `restart`）与跨协议版本停止更旧后台的规则由 #436 修订；草稿与最终回复的纯文本格式（不设 `parse_mode`）由 #485 改为 Markdown 文本实体，再由 #494 改为富消息。
- [ADR 0012](adr/0012-backend-owns-session-settings.md)：会话设置由后台持有并取代 profile 副本，`configure` 成为显式创建会话与修改设置的唯一命令，`submit` 只面向已有会话并支持核对 `expected_settings`；草稿会话逾 24 小时且无观察者时由后台清理，Session 项目绑定与 IPC 路径改存规范路径原始字节数组；TUI 执行中与 `configure` 在途排队规则由 ADR 0014 移除。
- [ADR 0013](adr/0013-user-image-input.md)：用户图片输入覆盖对话原语（`png`/`jpeg`/`webp`/`gif` 文件头魔数识别、保序 `MessageSemantic::Image` 与单轮上限）、会话库内容寻址 `blobs` 表、`PlannedTurnRequest` 读取前精确帧计长、模型 `input` 输入模态与五种协议同源流式编码、`32 MiB` 本地请求体预算与远端 `HTTP 413` 分离，以及 CLI `--image`、TUI 内联图片与 `/tmp` 私有暂存、Telegram 私聊单图与 `media_group_id` 相册合并输入；TUI 前端排队图片规则由 ADR 0014 移除，打开时全扫 `blobs` 核验由 #441 改为派生表 `blob_meta`（v13）、读时核验字节与 `32 MiB` redb 页缓存上限。
- [ADR 0014](adr/0014-model-context-domain.md)：引入纯同步零 I/O 领域 crate `lattice-context` 与 `NodeId` 上移，在同一会话树上分离人类 Transcript 与模型上下文双读路径；定义开放来源标识 `Channel`、通用输入 `ContextInput` 与强类型批量编辑 `ContextOp`/`ContextEdit`，拆解 `Node::UserMessage` 为独立 `Node::Input` 与 `Step 0` 的 `TurnStartMeta` 以解耦上下文投喂与 Turn 触发，新增 `expected_position` 乐观位置基线，并前置移除 TUI 前端消息排队功能。
- [ADR 0015](adr/0015-retain-sessions-across-store-format-upgrades.md)：会话库从格式版本 `11` 起升级时保留旧会话：每次升版登记规范 JSON 层的转换，硬切须维护者批准并显式登记；转换前留副本且只保留最近一份，提交结果不确定时停写、重开后核对；打开仍不迁移，由 `lattice daemon restart` 与 `install` 经用户确认后触发；门禁按转换链核对全部历史夹具的保留语义。
- [ADR 0016](adr/0016-context-exchange-protocol.md)：上下文交换协议 CXP 由本仓库的 `lattice-cxp` 持有，以 lancet 协议的零重放、回执与五种结局为核心，不兼容 MCP，技能经 CXP 节点接入；CXP 节点监听 `~/.lattice/nodes/<名字>.sock`，会话在会话设置的 `node_names` 中保存要用的节点名，新会话的默认名单取自 `~/.lattice/nodes.toml` 的 `default`；`act` 移到 LATTICE，每次由受 seccomp 白名单与分配器上限约束的 `lattice-act` 进程运行 Starlark；子调用先记录再分发，存为 `act` 槽位内的记录，effect 由记录派生并投影给模型；执行器返回的每种结局都写入槽位终态，Cancelled 与 Deadline 成为终态结局；落实 ADR 0009 第 7 节的接回清单与 ADR 0011 第 14 节的 IM 工具规则。

ADR 与合同的分工见[文档写作](governance/writing.md#文档放在哪里)。
