---
status: active
---

# 测试工程

> 类型：工程合同
> 上位依据：[项目宪章](../governance/charter.md)、[宿主平台](../architecture/platform.md)

本文规定测试的分层、外部 harness 怎样驱动被测产品、怎样构建被测产物与运行测试，以及失败证据与 CI 门禁。

测试直接锚定生产代码的行为，是行为的直接依据：测试的意图写在测试名与所在文件的模块文档里，要了解某项行为由哪些测试锁定，读测试代码。文档怎样写到测试见[文档写作](../governance/writing.md#文档放在哪里)。

| 问题 | 出处 |
| --- | --- |
| 一项行为要不要测试、放在哪一层 | [工程规范](engineering.md#测试) |
| 某项行为由哪些测试锁定 | 各 crate 的测试模块与 `tests/`，以及 [`crates/lattice-system-harness/tests/`](../../crates/lattice-system-harness/tests) |
| 产品命令的用法 | [使用说明](../usage.md) |

## 测试层

| 层 | 验证什么 | 入口 |
| --- | --- | --- |
| crate 单元与集成测试 | 代码结构保证不了的核心业务逻辑与数据流：协议编解码与错误映射、安全策略、存储格式与损坏校验、存储层的模拟提交错误、跨模块的错误属性与私有持久数据，以及算法 | 各 crate `src/` 中的测试模块与 `tests/` |
| 快速二进制黑盒 | CLI 帮助、配置、环境隔离与子命令输出 | harness 的 `fast_*` |
| Direct-Local 产品场景 | 系统整体功能 | harness 的 `direct_*`（含崩溃屏障目标 `direct_crash_barriers`）与 `pty_tui_smoke` |
| 人工体验检查 | 交互感受、可读性与操作体验，例如颜色辨识与真实终端行为 | 人类操作与评审 |

- 产品场景经构建出的 `lattice` 与 `lattice-daemon` 二进制及正式配置走真实产品路径；新增产品场景放在外部 harness，场景意图写在测试文件的模块文档与测试名里。
- 产品场景选中等以上复杂度的组合，例如多步 Turn 中途崩溃后重开，一个场景核对多处结果。
- 场景与夹具按真实使用构造：正常操作，读写失败、断线、崩溃等普通故障，以及用户配置、模型响应与其他外部输入。
- 断言按合同核对具体语义：任务结局、接受回执、观察结果与历史查询分别判断；例如“接受结果暂时未知”与“任务失败”是两种结论。

## harness 的原则

```mermaid
flowchart LR
    S["场景与隔离环境"] --> D["外部进程驱动"]
    B["已构建的 lattice 与 lattice-daemon 二进制"] --> D
    D -->|公开 CLI、Local IPC 或 PTY| P["产品路径"]
    P -->|正式 provider 协议| F["本地 fake LLM"]
    P -->|CXP v2| N["本地假 CXP 节点"]
    P -->|文件操作| W["场景工作区"]
    P -->|输出与退出状态| A["断言与证据记录"]
    W -->|可观察文件状态| A
```

| 原则 | 做法 |
| --- | --- |
| 只经公开入口 | harness 经 `LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` 取得被测前后台二进制，经公开 CLI、Local IPC 与 PTY 驱动；它只依赖通用的系统、序列化、临时目录、PTY 与 Git 库，由 `cargo xtask harness-boundary` 检查 |
| 产品只有一条路径 | 场景经正式入口与正式配置驱动产品：fake LLM 经场景 HOME 的 `providers.toml` 与 `lattice auth set` 接入；产品代码中测试与用户走同一流程 |
| 私有状态 | 公开接口之外的内部表编码、引用事务与 fsync 故障，由对应库的测试保护 |
| fake provider 确定 | 使用与官方 provider 相同的协议与 TLS，对场景保证计数准确、回复确定、失败有界，见 [`fake_llm.rs`](../../crates/lattice-system-harness/src/fake_llm.rs) 的模块文档 |
| 元数据 | 场景默认写入 `[metadata] auto_refresh = false`，使用内置快照或场景写入的缓存；拉取与写缓存由 `lattice-llm` 的局部测试验证，触发时机由 `lattice-server` 的局部测试验证 |
| SIWC | `chatgpt` 的 endpoint 由产品固定，harness 场景覆盖其余 provider；SIWC 的本地逻辑由 `lattice-llm` 的局部测试验证，与 OpenAI 的交互（登录、id token 校验、刷新、登出与账号模型列表）由真实账号人工验证 |

### 被测二进制

```text
LATTICE_BIN 或 LATTICE_DAEMON_BIN 未设置、路径不存在、不能规范化或不可执行  → 验证失败
否则                                                                      → 各自规范化为绝对路径；不猜同目录，切换场景工作目录后目标不变
```

- 被测二进制与验证对象相符：文件存在、可执行与路径规范化证明不了二进制是最新的，调用者核对 `lattice` 与 `lattice-daemon` 的来源、构建配置与所测工作区。
- `xtask ci` 只在 `LATTICE_BIN` / `LATTICE_DAEMON_BIN` 未设置时补入当前检出的 Cargo target 目录下的 `debug/` 路径；在 worktree 中显式指向本 worktree 的产物。

### 假工具与故障注入

- [`act` 场景](../../crates/lattice-system-harness/tests/direct_cxp/main.rs)使用无测试 feature 的后台、同一构建的 `lattice-act` 和场景内的[假 CXP 节点](../../crates/lattice-system-harness/tests/direct_cxp/node.rs)。假节点通过场景主目录下的套接字收发 CXP v2 帧，按请求控制回复和断连，供场景观察调用与结算。
- 需要假执行器的场景配合开启 `lattice-server/test-fake-tools` 构建的 `lattice-daemon` 二进制与 harness 的 `fake-tools` feature，在后台首次启动前经 `ScenarioWorld::set_env("LATTICE_TEST_TOOLS", ...)` 传入逗号分隔的工具名启用假执行器。
- 崩溃、调度交错与模拟错误由后台 feature `test-crash-barriers`（转发 `lattice-session/test-crash-barriers`）插桩，钩子只在这个 feature 下编译；构建被测后台时显式开启 `lattice-server/test-crash-barriers`，harness 用 `crash-barriers` feature 启用对应场景。

| 插桩 | 作用 |
| --- | --- |
| 提交后停点 | 会话库事务提交后写出停点标记并停住；场景核对标记后以 SIGKILL 中断后台 |
| 调度窗口 | 暂停一个异步任务，后台其余部分照常服务，用于构造并发交错 |
| 模拟错误 | 让会话库提交返回指定错误 |

新增崩溃点沿用提交后停点机制。

## 场景的共同规则

每个 harness 场景都按本节准备、计时、清理与留证；场景特有的准备与断言留在该场景的测试里。

### 场景隔离

| 资源 | 做法 |
| --- | --- |
| 项目、HOME/XDG 与会话状态 | 每个场景独占各自的临时目录 |
| 端口 | 由操作系统分配 |
| 子进程环境 | `git`、`lattice` 与 `lattice-daemon` 子进程从 `env_clear()` 后的允许列表启动；开发者的 HOME、Git 配置、凭据与 provider 环境留在场景之外 |
| “变量不存在” | 移除变量；设为空值表示变量已定义 |
| 项目中的 `.env` | 产品只从后台启动环境与配置目录取配置；负向场景在场景项目中写入 `.env` 与 `providers.toml`，核对它们不起作用 |
| 并发与取消 | 用 `ResponseGate` 等可控事件与有界等待同步；每个场景自己完成同步，结果与其他场景的执行顺序无关 |
| 夹具与断言 | 通用驱动共享；场景专用的夹具与断言留在该场景 |
| 记录 | 每个场景记录自己的 gate、进程对象与实际命中的窗口；涉及会话库状态的场景记录状态摘要、树形 `log` 与 `session turn` 输出，失败时写入 bundle |

### 超时与进程生命周期

| 场景 | 每条命令 | 整个场景 |
| --- | --- | --- |
| 普通 Direct-Local | 30 秒 | 180 秒 |
| PTY smoke | 120 秒 | 300 秒 |

- 数值由 `ScenarioSpec` 与场景配置维护；修改时写明适用场景与原因，场景停滞时先定位原因。
- 每次启动命令的上限为 `min(step_timeout, remaining_total)`；命令预算从 spawn 开始计时，provider request、stall、release 与最终 wait 共用剩余预算。
- 这些是驱动的等待上限。产品内部的 [Turn deadline](../architecture/session/acceptance.md#模型请求与执行预算) 由会话合同维护；驱动超时之后，产品是否已发生效果、是否已持久关闭，从产品状态读取。
- 前端子进程与产品后台各在独立的 Linux 进程组中运行；超时与受控中断保留已收集的输出，回收子进程并清理进程组。命令结果的判定见 [`CommandOutcome`](../../crates/lattice-system-harness/src/driver.rs)。
- PTY raw 模式用回车 `\r` 提交；读取输出时按 deadline 等待，阻塞的 read 同样受超时约束。
- `Direct-Local`、`fast_*`、`pty_tui_smoke` 与 `tui_mock` 统一显式管理场景自有后台，与开发者正在运行的后台、虚拟机或容器镜像互不干扰；已选场景的环境故障按失败报告：
  - **显式启动与环境快照**：需要后台的场景在录入凭据或发起前端调用前，经 `ScenarioWorld::start_daemon`（或 `start_daemon_with`）以直接子进程与独立进程组启动 `$LATTICE_DAEMON_BIN --state-root <场景状态根>`（按需附带 `--drain-timeout`）。启动时从场景环境变量白名单取一份快照传给后台，后续前端环境的改动不影响已运行的后台；需要修改后台环境（根证书、`HOME`、`LATTICE_TEST_TOOLS`、崩溃屏障变量等）时，经 `restart_daemon` 或 `restart_daemon_with` 显式重启。
  - **限时就绪探测**：启动后在有截止时间的轮询中等待后台就绪，截止时间取场景剩余预算与 `5` 秒中的较小值，每次公开的 `lattice --json daemon status` 探测请求受同一截止时间约束（退出码 `0` 且 `stopping == false`），并在探测成功后经 `api.sock` 的 `SO_PEERCRED` 核对监听者确为自有直接子进程，不以 `api.sock` 文件存在判定就绪；轮询期间同时检查直接子进程是否提前退出，提前退出时立即失败并报告退出码与 `stderr`。
  - **显式重启与单次停止**：`restart_daemon` 先停止当前后台并确认其完全退出，再按指定环境快照启动并等待就绪；`stop_daemon` 只执行停止、清理与残留检查，绝不隐式重启，也不重置场景预算。

后台的清理与残留检查顺序：

```text
1. 场景显式启动后台时，保存直接子进程句柄、独立进程组号与组成员身份
2. 结束或显式停止时，在场景剩余单步期限内请求正常 daemon stop，等待已接管的任务与必要收尾
3. daemon stop 干净返回时，立即核验 api.sock 已撤下、owner.lock 可以取得
4. 在有上限的时间窗内等待自有后台进程组退空；超时按失败报告
5. 组首领先退出、正常停止失败、预算耗尽或断言 panic 时，只对核验过进程身份的自有后台进程组强制清理并回收直接子进程，不误杀非自有进程
6. 按 /proc/<pid>/cmdline 扫描 lattice-daemon --state-root <场景状态根> 执行残留检查（只用于发现残留，不作为归属来源）；存在残留或非自有后台时按失败报告
7. 确认清理完成后再删除临时状态；未确认清理完成时保留诊断与所需状态，原始断言仍是首要失败
```

判断整个组是否退出，以进程组是否退空为准。超时后重试之前，先确认旧验证进程已经退出；编译并发与重型验证的数量按[工程规范](engineering.md#验证)执行。

## 构建与运行

### 构建被测产物

后台与安装脚本场景都从 `lattice-daemon` 所在目录取 `lattice-act`。`lattice-act` 使用[独立工作区](../architecture/crates.md#组件与依赖关系)，须单独调用 Cargo，指定与主工作区相同的 target 目录。以下命令使用默认的 `target/`。

```sh
# 调试构建，并导出被测前后台二进制与失败 bundle 目录的绝对路径
cargo build --manifest-path crates/lattice-act/Cargo.toml --bin lattice-act --target-dir target
cargo build -p lattice-cli -p lattice-daemon --bins
export LATTICE_BIN="$(pwd)/target/debug/lattice"
export LATTICE_DAEMON_BIN="$(pwd)/target/debug/lattice-daemon"
export LATTICE_HARNESS_FAILURE_DIR="$(pwd)/target/harness-failures"

# 锁定依赖的 release 构建，并核对三个产物的 SHA-256
cargo build --locked --release -p lattice-cli -p lattice-daemon --bins
cargo build --locked --release --manifest-path crates/lattice-act/Cargo.toml --bin lattice-act --target-dir target
sha256sum target/release/lattice target/release/lattice-daemon target/release/lattice-act
```

| 原则 | 做法 |
| --- | --- |
| 被测二进制与验证对象相符 | `LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` 指向同一批构建产物的绝对路径；`cargo test -p lattice-system-harness` 的工作目录是 crate 目录，相对路径会落在那里；worktree 中指向本 worktree 的产物，见[被测二进制](#被测二进制) |
| 测试与产品的 profile 分开 | `cargo test --release` 只切换测试自身的 profile；验证 release 产品时，先构建 release 产物并更新 `LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` |
| 带 feature 的产物只用于对应场景 | 带 `lattice-server/test-fake-tools`、`lattice-server/test-crash-barriers` 的构建会覆盖 `target/debug/lattice-daemon`（`cargo xtask ci` 第二轮也会覆盖）；之后做普通验证前先重新构建无 feature 的 `lattice-daemon` |
| 工具链固定 | Rust 工具链版本以 [`rust-toolchain.toml`](../../rust-toolchain.toml) 为准，`xtask ci` 与 `rollout` 会核验 |

### 运行测试

```sh
# 主工作区的单个 crate
cargo test -p <crate>

# harness：单个场景文件，或全部默认场景
cargo test -p lattice-system-harness --test <场景文件名>
cargo test -p lattice-system-harness

# 主工作区与独立工作区
cargo test --workspace
cargo test --manifest-path crates/lattice-act/Cargo.toml --target-dir target

# 假工具与崩溃屏障场景：先构建带测试 feature 的后台
cargo build -p lattice-daemon --bin lattice-daemon \
  --features lattice-server/test-fake-tools,lattice-server/test-crash-barriers
cargo test -p lattice-system-harness --features fake-tools,crash-barriers
```

- 过滤执行测试时，从输出确认目标测试实际运行（`0 passed` 表示没有命中）；需要完整名称时加 `-- --exact`。
- 失败 bundle 默认写入 `crates/lattice-system-harness/target/harness-failures/`，设置 `LATTICE_HARNESS_FAILURE_DIR` 时写入该目录。

### 验证集与显式 feature

`xtask ci`、`ci.yml` 与 `full-gate.yml` 均按两轮运行：第一轮[构建](#构建被测产物)无测试 feature 的 `lattice-act`、`lattice` 与 `lattice-daemon`，运行全部 crate 默认测试与默认 harness 场景；第二轮先对 `lattice-server`、`lattice-daemon`（`--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers`）及 `lattice-system-harness`（`--features fake-tools,crash-barriers`）执行 clippy，再用 `--features lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 构建 `lattice-daemon` 覆盖 `target/debug/lattice-daemon`（前端 `lattice` 沿用第一轮产物，`LATTICE_BIN` 与 `LATTICE_DAEMON_BIN` 路径不变），运行 `lattice-server`（`test-fake-tools,test-crash-barriers`）与 `lattice-system-harness`（`fake-tools,crash-barriers`）的全部目标。

| 验证集 | 内容 | 运行 |
| --- | --- | --- |
| 普通验证 | 默认启用的快速、Direct-Local 与 PTY 场景，配无测试 feature 的三个发布二进制 | 三处 CI 门禁第一轮、`rollout`（release 二进制）；本地按需 |
| 假工具场景 | `lattice-server` 的假执行器测试，以及标有 `#[cfg(feature = "fake-tools")]` 的工具循环场景（需要带 `lattice-server/test-fake-tools` 的 `lattice-daemon` 二进制、harness 的 `fake-tools` feature 与后台启动前设置的 `LATTICE_TEST_TOOLS`） | 三处 CI 门禁第二轮；本地按影响范围构建运行 |
| 崩溃屏障 | `direct_crash_barriers`：需要带 `lattice-server/test-fake-tools,lattice-server/test-crash-barriers` 的 `lattice-daemon` 二进制与 harness 的 `fake-tools,crash-barriers` feature | 三处 CI 门禁第二轮；本地按影响范围构建运行 |

报告列明测试目标、feature、构建模式与实际结果；普通套件的结论只覆盖普通套件。

## 失败证据

- 原始断言始终是首要失败；目录占用、清理、写入或扫描失败作为附加的证据错误记录。
- 命令诊断先于 bundle I/O 形成，持久化失败时报告里仍有退出、超时、清理与输出完整性信息。
- 只有失败的场景写 bundle；bundle 的位置、命名、占用锁与内容见 [`artifacts.rs`](../../crates/lattice-system-harness/src/artifacts.rs) 的模块文档。
- 只把与当前提交、产物身份相符的记录当作验证依据：核对 bundle 的目录时间确认属于本轮运行，下载 CI 产物后先核对对应提交；读 bundle 时依次区分主断言、命令终止与输出完整性、清理或扫描错误。

| 位置 | 内容 |
| --- | --- |
| `crates/lattice-system-harness/target/harness-failures/<场景>/` | 单独运行 harness 时的失败 bundle |
| `target/harness-failures/<场景>/` | 本地 `xtask ci` 或 `LATTICE_HARNESS_FAILURE_DIR` 指定目录的失败 bundle；远程对应产物 `harness-failures-ubuntu-latest`、`harness-failures-full-gate` |
| `target/rollout/rollout-alpha-<yyyymmddTHHMMSSZ>.json`、`target/rollout/alpha-latest.json` | rollout 主记录与最近一次记录（远程产物 `rollout-alpha-record`）；rollout 的失败 bundle 在 `target/rollout/harness-failures/<场景>/`，记入 `failure_artifacts` |
| 远程产物 `nightly-binaries`、Release `nightly` 的附件 | rollout 通过时的三个 release 二进制与记录；按记录中的 `commit_sha` 与 `artifacts` 追溯来源 |

```sh
jq '{schema_version, commit_sha, artifacts, verdict, rejection, steps: [.steps[] | {id, status}]}' target/rollout/alpha-latest.json
```

### 脱敏与完整性

- 原始 stdout/stderr 只在测试进程中供解析与断言使用；输出错误与持久副本先脱敏，报告中只出现泄露的位置。
- 失败报告只打印到终端，并给出完整脱敏副本的路径。
- 已保留为历史证据的性能或故障 bundle 保持原样；需要重新评估时另记来源与结论。

## CI 与发布证据

- CI 经 Cargo、公开的 xtask 入口或已构建的二进制调用验证；格式、lint、生成物一致性、依赖边界与行为测试各自给出失败信号。

| 入口 | 职责 |
| --- | --- |
| `.github/workflows/ci.yml` | 普通 PR 与 main push 验证：先检查文档链接，再执行两轮验证（含测试 feature 的 clippy）与依赖边界检查；只改 Markdown 的 PR 只运行文档链接检查 |
| `.github/workflows/full-gate.yml` | 手动或定时的完整验证：执行两轮验证（含测试 feature 的 clippy）与 alpha release rollout；rollout 通过后由 `publish-nightly` 按下文条件更新滚动预发布 `nightly` |
| `cargo xtask docs-check` | 检查 Git 跟踪的 Markdown 文件中相对链接的目标文件与标题锚点 |
| `cargo xtask ci` | 本地两轮验证编排（第二轮覆盖 `target/debug/lattice-daemon`），控制编译并发与每个 crate 的测试超时 |
| `cargo xtask rollout --channel alpha` | 对锁定的无测试 feature release 构建记录产物身份、依赖边界与生产形态验证步骤；要求跟踪文件干净 |

```sh
cargo xtask docs-check
cargo xtask ci
env -u LATTICE_BIN -u LATTICE_DAEMON_BIN cargo xtask ci   # 在 worktree 中改用本仓库的 target/debug 产物
cargo xtask rollout --channel alpha
gh workflow run full-gate.yml --ref main -f publish_nightly=true   # 在 main 上手动运行完整验证并更新 nightly
```

- rollout 在全部必需步骤实际通过时通过：失败、阻塞或跳过都算未通过，测试步骤要有非零的通过数。步骤结果逐步保存，未执行的步骤保持阻塞，失败证据与产物身份关联到对应构建。正式发布由维护者执行，见[项目宪章](../governance/charter.md)。
- 滚动预发布 `nightly` 只在 main 的定时运行或勾选 `publish_nightly` 的手动运行中更新：`publish-nightly` 核对 rollout 记录的 `verdict` 为 `pass`、`commit_sha` 为本次运行的提交、三个二进制的 SHA-256 与记录一致，再把它们打包为 `lattice-nightly-x86_64-unknown-linux-gnu.tar.gz`，连同 `SHA256SUMS` 与 `rollout-record.json` 替换旧的 `nightly`；`nightly` 已是同一提交的完整发布时跳过。同一分支上的 `full-gate` 依次运行，较早的提交不会覆盖较新的 `nightly`。只有这个 job 持有 `contents: write`，它不检出也不运行仓库代码。
- `.githooks/pre-commit` 只阻止误暂存被忽略的文件，测试由上表的入口运行。

## 验证

- 修改驱动或证据机制时，先验证超时、清理、脱敏与报告的直接边界，再选必要的 harness 场景。
- 核对实际行为的入口：[harness 局部指引](../../crates/lattice-system-harness/AGENTS.md)、[场景定义](../../crates/lattice-system-harness/src/scenario.rs)、[进程驱动](../../crates/lattice-system-harness/src/driver.rs)、[harness manifest](../../crates/lattice-system-harness/Cargo.toml)、[普通 CI](../../.github/workflows/ci.yml)、[完整验证](../../.github/workflows/full-gate.yml)、[本地验证入口](../../xtask/src/ci.rs)与 [rollout](../../xtask/src/rollout.rs)。
