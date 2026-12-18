---
status: active
---

# Crate 职责与依赖边界

> 类型：架构合同
> 上位依据：[项目宪章](../governance/charter.md)、[工程规范](../development/engineering.md)
> 决策记录：[ADR 0011](../adr/0011-im-gateway-inside-backend.md)、[ADR 0014](../adr/0014-model-context-domain.md)、[ADR 0016](../adr/0016-context-exchange-protocol.md)

本合同规定上下文交换协议（`lattice-cxp`）、CXP 网关（`lattice-cxp-gateway`）、脚本进程（`lattice-act`）、本地 IPC 协议（`lattice-ipc`）、本地前端客户端门面（`lattice-local`）、后台协调服务（`lattice-server`）、进程内 IM 网关库（`lattice-im`）、独立后台宿主（`lattice-daemon`）与前端（`lattice-cli`、`lattice-tui`）的职责切分、类型归属、依赖边界门禁与线上形状快照门禁。

## 组件与依赖关系

`lattice-act` 使用独立的 Cargo 工作区，避免 `starlark` 为 `serde_json` 启用的 `arbitrary_precision` 经特性合并改变主工作区的 JSON 数值解码。

```mermaid
flowchart LR
    GATEWAY["lattice-cxp-gateway"] --> CXP["lattice-cxp"]
    GATEWAY --> CONV
    GATEWAY --> STORE
    ACT["lattice-act"] --> CXP
    CLI["lattice-cli"] --> TUI["lattice-tui"]
    CLI --> LOCAL["lattice-local"]
    DAEMON["lattice-daemon"] --> SERVER["lattice-server"]
    DAEMON --> IM["lattice-im"]
    DAEMON --> IPC["lattice-ipc"]
    DAEMON --> STORE["lattice-store"]
    IM --> SERVER
    IM --> IPC
    IM --> STORE
    IM --> REDACT["lattice-redact"]
    IM --> NET["net-guard"]
    TUI --> LOCAL
    LOCAL --> IPC
    LOCAL --> STORE
    LOCAL --> CTX["lattice-context"]
    LOCAL --> CONV["lattice-conversation"]
    SERVER --> CXP
    SERVER --> GATEWAY
    SERVER --> IPC
    SERVER --> STORE
    SERVER --> REDACT
    SERVER --> LLM["lattice-llm"]
    SERVER --> PROFILE["lattice-profile"]
    PROFILE --> STORE
    SERVER --> AGENT["lattice-agent"]
    SERVER --> SESSION["lattice-session"]
    SERVER --> CTX
    SERVER --> CONV
    LLM --> STORE
    LLM --> REDACT
    LLM --> NET
    IPC --> SESSION
    IPC --> CTX
    IPC --> CONV
    SESSION --> CTX
    CTX --> CONV
```

| Crate | 持有的状态与类型 | 执行的规则 | 对外接口 |
| --- | --- | --- | --- |
| [`lattice-cxp`](../../crates/lattice-cxp/src/lib.rs) | [上下文交换协议](cxp/README.md)的消息、目录声明、结局、回执、版本与线上形状基线 | 帧编解码、形状校验、目录摘要计算、回执裁剪、节点名解析与套接字路径计算 | 根模块显式重导出协议类型与操作入口，公开子模块 `act` 提供管道消息和读写入口 |
| [`lattice-cxp-gateway`](../../crates/lattice-cxp-gateway/src/lib.rs) | 每轮的 CXP 挂载、连接、实例身份和冻结目录 | [CXP 网关](cxp/gateway.md)的默认名单、连接与路径核对、调用、取消和回执对账 | `CxpGateway`、`CxpMount`、`SubcallSettlement` 与 `GatewayError` |
| [`lattice-act`](../../crates/lattice-act/src/main.rs) | 单次命令的 CXP 挂载、Starlark 全局环境与打印缓冲 | 生成说明、静态检查、求值、管道子调用、内存与系统调用限制 | 纯二进制，使用 `lattice-cxp` 的[脚本管道](cxp/act.md#进程接口) |
| [`lattice-ipc`](../../crates/lattice-ipc/src/lib.rs) | 本地 IPC 的请求、响应、登录帧、视图、状态与错误类型，模型与凭据展示类型，版本无关的控制停机帧，`PROTOCOL_VERSION` 与线上形状基线 | 单帧上限与魔数校验，版本不兼容时报出双方协议号与对端进程号，本机身份、对端与目录权限核验，提交前的帧长计算 | 根模块显式重导出的协议与展示类型，以及线上消息引用的领域只读值类型；唯一公开子模块 `ipc` 提供帧读写与核验入口 |
| [`lattice-local`](../../crates/lattice-local/src/lib.rs) | 客户端句柄（`LocalClient`、`LocalTurn`）、登录客户端与授权链接包装 | 连接已经运行的后台，提交、取消与回执交接，观察流与空闲判定，跨版本停止更旧后台，请求身份生成，提交前本地预检，日志初始化 | 扁平的显式重导出门面；前端经 `LocalTurn` 观察会话，不接触 IPC 帧 |
| [`lattice-server`](../../crates/lattice-server/src/lib.rs) | 实例锁与监听端点、`Backend` 与 `Owner` 运行态、组件托管器、进程内服务门面 `Service`、IM 平台凭据存储、会话门面与 `TurnCoordinator` | 后台准入与有界停机、IPC 与进程内共用的操作分发、组件挂载与重新挂载、会话与 Turn 协调、[`act` 执行器](cxp/executor.md)、工作区路径解析与项目绑定、错误映射与展示类型转换 | 见下文的公开面 |
| [`lattice-redact`](../../crates/lattice-redact/src/lib.rs) | 无持久状态；脱敏器 `Redactor` 与策略类型 | 已知凭据替换、形状规则与单行规整，见[文本脱敏与诊断规整](sanitization.md) | `Redactor`、策略类型与规整函数 |
| [`lattice-im`](../../crates/lattice-im/src/lib.rs) | 网关实例、平台身份键、相册收集、私有台账与确认游标 | 读取 IM 配置与凭据，台账的打开、升级与相位维护，Telegram 私聊接入、下载核验、回复与停机排空，见[IM 网关](im.md) | 网关构造与初始化入口、台账格式查询与升级，只供 `lattice-daemon` 使用 |
| [`lattice-daemon`](../../crates/lattice-daemon/src/main.rs) | 启动参数、宿主生命周期回调、systemd 通知、IM 组件宿主与配置目录监视 | 启动参数校验、信号监听、组件注册、就绪与停机通知、进程退出码映射，实例锁保持到进程退出 | 纯二进制，不提供库目标，不定义测试转发 feature |

### `lattice-server` 公开面

内部子模块全部私有，不重导出其他 crate 的领域类型：

| 公开层级 | 导出条件 | 内容 |
| --- | --- | --- |
| 生产公开面 | 无条件导出 | 支持的会话库格式号 `current_store_format_version`；后台宿主入口 `serve` 及其退出与生命周期类型；组件注册、重新挂载与 panic 作用域接口；进程内服务门面 `Service` 与只读观察句柄；IM 平台凭据存储 |
| 测试专用导出 | `#[cfg(any(test, feature = "test-utils"))]` | 测试用的 `serve` 变体、会话门面、错误与配置拒绝类型、工作区路径类型、Turn 执行入口与工具执行接缝 |

## 类型归属与门面传递

| 类型类别 | 定义与持有者 | 跨边界传递规则 |
| --- | --- | --- |
| 构建期版本号与构建身份 | `lattice-cli`、`lattice-daemon` 与 `lattice-act` 的 `build.rs`，共用 `crates/build_info.rs` | 只由三个二进制的构建脚本生成，库 crate 不自行推导。版本为 `alpha-<提交者 UTC 日期>`；身份为提交号前 12 位，工作区有本地改动时加 `+dirty`（只表示存在本地改动，不区分改动内容），取不到时为 `未知`。`lattice-act --build-id` 输出构建身份。`lattice-daemon` 把身份交给后台，供 [`act` 执行器核对](cxp/executor.md#启动与开轮)并由 `DaemonStatus.build_id` 报出；`lattice-cli` 在 `restart` / `install` 后比较，提示规则见[实现模块与公开操作](session/operations.md#实现模块与公开操作) |
| 本地 IPC 协议号 | `lattice-ipc` | 前后台二进制的 `--version` 与 `DaemonStatus.protocol_version` 读取同一来源 |
| 支持的会话库格式号 | `lattice-session`，经 `lattice-server` 转交 | `lattice-daemon --version` 与 `DaemonStatus.store_format_version` 读取同一来源；显示二进制支持的格式，不读取磁盘上的会话库 |
| IPC 请求、响应、登录帧与传输材料 | `lattice-ipc` | `lattice-local` 与 `lattice-server` 只在内部使用，不放进各自的公开门面 |
| 登录授权 URL 包装 | 后台在 `lattice-llm`，前端在 `lattice-local`，各持一份独立类型 | 两端只经 IPC 的 `AuthKey` 交换；包装类型只能显式读出，不实现 `Debug`、`Display`、`Serialize` 或隐式转换 |
| IM 平台凭据、组件托管与进程内服务句柄 | `lattice-server` | 凭据存储供进程内组件只读访问；组件注册与重新挂载句柄供 `lattice-daemon` 使用；`Service` 暴露后台启动期的信任根，使 `lattice-im` 与 `lattice-daemon` 不依赖 `lattice-llm` |
| 模型查询与模型、凭据展示类型 | `lattice-ipc` | 后台在脱敏之后把 `lattice-llm` 的结果逐字段转换为展示类型，不经 JSON 往返，也不重新计算可用性、价格、档位或告警 |
| 供应商可用性诊断文案 | `lattice-llm` | 后台生成诊断并随凭据状态下发；IPC 层与前端不重复维护文案，也不在本地拼接配置路径 |
| 会话、对话与模型上下文领域值类型 | `lattice-session`、`lattice-conversation`、`lattice-context` | `lattice-conversation` 定义 `StopCause`，`lattice-session` 保存每次尝试，`lattice-context` 选择进入模型上下文的内容；`lattice-ipc` 只按线上消息所需选择性重导出只读值类型，再由 `lattice-local` 转给前端，会话库写入接口不出后台 |
| `--drain-timeout` 时长解析 | `lattice-ipc` | 只用于命令行参数，不进入线上格式 |

## 依赖边界门禁

[`xtask/src/crate_boundary.rs`](../../xtask/src/crate_boundary.rs) 检查下面四组规则，在本地 `cargo xtask ci` 与 `ci.yml`、`full-gate.yml` 中运行。

### 主工作区隔离

| 检查范围 | 禁止出现的包 |
| --- | --- |
| 主工作区启用全部特性后的完整解析图，含普通、构建和开发依赖 | `starlark`、`lattice-act` |

### 内部直接依赖规则

主工作区检查 `dependencies` 与 `build-dependencies`，独立工作区还检查 `dev-dependencies`。两者都检查可选、改名与 `target` 专属声明。

| 受检包 | 内部直接依赖规则 |
| --- | --- |
| `lattice-cxp` | 不依赖任何内部 workspace 成员 |
| `lattice-cxp-gateway` | 只允许依赖 `lattice-cxp`、`lattice-conversation`、`lattice-store` |
| `lattice-act` | 读取独立工作区的元数据，与主工作区成员同名的依赖只允许 `lattice-cxp` |
| `lattice-redact` | 不依赖任何内部 workspace 成员 |
| `lattice-context` | 只允许依赖 `lattice-conversation` |
| `lattice-session` | 只允许依赖 `lattice-context`、`lattice-conversation`、`lattice-store` |
| `lattice-ipc` | 只允许依赖 `lattice-session`、`lattice-conversation`、`lattice-context`、`lattice-store` |
| `lattice-tui` | 只允许依赖 `lattice-local` |
| `lattice-local` | 只允许依赖 `lattice-ipc`、`lattice-conversation`、`lattice-context`、`lattice-store` |
| `lattice-cli` | 只允许依赖 `lattice-local`、`lattice-tui` |
| `lattice-daemon` | 只允许依赖 `lattice-server`、`lattice-ipc`、`lattice-store`、`lattice-im` |
| `lattice-im` | 只允许依赖 `lattice-server`、`lattice-ipc`、`lattice-store`、`lattice-redact`、`net-guard` |
| `lattice-server` | 不依赖 `lattice-local` |

### 内部独占消费限制

适用于全部 workspace 成员的 `dependencies`、`build-dependencies` 与 `dev-dependencies`：

| 被保护内部包 | 唯一允许声明依赖的 workspace 成员 |
| --- | --- |
| `lattice-im` | `lattice-daemon` |

### 普通依赖闭包规则

在启用全部 workspace feature 时，沿普通依赖边（穿透外部中间包，忽略 dev 与 build 边）检查：

| 闭包根包 | 禁止出现在普通依赖闭包中的包 |
| --- | --- |
| `lattice-tui` | `lattice-server`、`lattice-llm`、`lattice-profile`、`lattice-agent`、`lattice-im`、`lattice-cxp-gateway` |
| `lattice-local` | `lattice-server`、`lattice-llm`、`lattice-profile`、`lattice-agent`、`lattice-im`、`lattice-cxp-gateway` |
| `lattice-daemon` | `starlark`、`lattice-act` |
| `lattice-cli` | `lattice-server`、`lattice-llm`、`lattice-profile`、`lattice-agent`、`lattice-im`、`lattice-cxp-gateway` |

`lattice-session` 与 `redb` 允许出现在前端的普通依赖闭包中：`lattice-ipc` 的线上类型复用 `lattice-session` 的会话视图类型，而 `lattice-session` 同时持有 `redb` 会话库实现。

## 线上形状快照门禁

线上格式的字段顺序、标签、空值省略或版本字节变化时，须递增对应协议的版本号。各协议独立逐字节比对基线，构造与更新方法见各自测试模块。

| 协议 | 版本号 | 测试模块 | 基线 |
| --- | --- | --- | --- |
| 本地 IPC | `PROTOCOL_VERSION` | [`lattice-ipc`](../../crates/lattice-ipc/src/wire_shape/mod.rs) | [`wire_shape.json`](../../crates/lattice-ipc/src/wire_shape.json) |
| CXP | `CXP_VERSION` | [`lattice-cxp`](../../crates/lattice-cxp/src/wire_shape/mod.rs) | [`wire_shape.json`](../../crates/lattice-cxp/src/wire_shape.json) |

`act` 管道消息只复用帧编解码，不属于 CXP，不计入其版本和快照。

## 范围之外

- 实例锁（`owner.lock`）、socket 绑定与清理时序、后台任务监督、工作区规范路径解析与凭据文件读写由 `lattice-server` 与 `lattice-llm` 承担，统一文本脱敏与单行规整原语由 `lattice-redact` 承担，`lattice-ipc` 与 `lattice-local` 不持有后台运行态或会话库写句柄。
- `lattice-system-harness` 的零产品 crate 依赖与生产 `test-*` feature 隔离由 [`xtask/src/harness_boundary.rs`](../../xtask/src/harness_boundary.rs) 独立检查，见[测试工程](../development/testing.md)。
