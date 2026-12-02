---
name: review-cli-help
description: >-
  新增或修改 `lattice`、`lattice-daemon` 的子命令、选项、参数占位符、帮助文字或参数错误处理后，或被要求统一检查全部帮助信息时使用。
  构建二进制，运行预检脚本，逐项审查帮助正文并核对参数错误，交付分组的问题清单与核验范围。
---

# 审查 CLI 帮助信息

本技能审查 `lattice` 全部子命令与 `lattice-daemon` 的 `--help`、`-h` 帮助文本和参数错误提示，确认它们符合现行规则，并且与实现、合同一致。

## 何时使用

| 情况 | 是否使用本技能 |
| --- | --- |
| 新增或修改 `lattice`、`lattice-daemon` 的子命令、选项、参数占位符或帮助文字 | 使用 |
| 修改命令行参数的解析、参数错误的文字或退出码 | 使用 |
| 被要求统一检查全部帮助信息 | 使用 |
| 命令执行时输出的结果、错误、警告、提示与确认提问 | 不使用，改用 [apple-hig-writing](../apple-hig-writing/SKILL.md) |
| `--json` 输出的字段与结构 | 不使用，按对应命令的合同 |

## 术语

| 术语 | 含义 |
| --- | --- |
| 命令路径 | 从 `lattice` 起的子命令序列，如 `lattice daemon restart`；`lattice-daemon` 本身也是一条命令路径 |
| 帮助正文 | 一条命令的 `--help` 输出 |
| 规则源 | 规范 1 列出的现行规则 |
| 预检脚本 | 本技能目录下的 `scripts/collect_help.py` |
| 错误项、复核项 | 预检脚本输出中分别以 `[ERROR]`、`[WARN]` 开头的行 |

## 工作流程

1. **读取规则源**：读完规范 1 列出的规则源。
2. **构建二进制**：在仓库根目录执行下面的命令，以退出码 `0` 结束后继续。

   ```sh
   CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build -p lattice-cli -p lattice-daemon --bins
   ```
3. **运行预检脚本**：在仓库根目录执行 `python3 .agents/skills/review-cli-help/scripts/collect_help.py`，参数与输出见规范 2。
   - 退出码 `2`：找不到二进制。回到第 2 步，或用参数指定二进制路径。
   - 退出码 `0` 或 `1`：继续，并把每个错误项记入问题清单的“必须修复”组。
4. **审查帮助正文**：
   - 逐条阅读帮助正文，按规范 3 的五个维度逐项核对；
   - 逐个判断复核项中的括号说明是否必要：必要的记下理由，不必要的记入“建议精简”组。
5. **核对参数错误**：按规范 4 构造输入，并核对输出：
   - 本次新增或改动的每条命令都要核对；
   - 被要求统一检查全部帮助信息时，每个子命令组至少核对一条命令。
6. **修复与复验**：任务要求修复时，修改后按规范 5 复验，直到复验全部通过；只要求审查时，跳过本步。
7. **检查并输出**：按“检查清单”逐项检查，再按“输出”一节交付。

## 规范

### 1. 规则源

| 规则源 | 内容 |
| --- | --- |
| [lattice-cli 工作指引的“帮助与参数错误”](../../../crates/lattice-cli/AGENTS.md#帮助与参数错误) | 统一入口与注册表、单版精简中文、占位符与术语、`--json` 与全局选项、错误脱敏 |
| [lattice-daemon 工作指引](../../../crates/lattice-daemon/AGENTS.md) | `lattice-daemon` 二进制的约束 |
| [领域术语表](../../../docs/reference/glossary.md) | 术语的定义，以及标为 `_Avoid_` 的词 |
| 对帮助文字有明确要求的合同条款 | 先在 [lattice-cli 工作指引的“先读”表](../../../crates/lattice-cli/AGENTS.md#先读)中，找到本次改动的命令对应的合同。合同中有条款规定帮助里必须出现的说明时，读取该条款。例如[费用估算](../../../docs/architecture/llm/usage.md#费用估算)要求未知费用显示 `-` |

### 2. 预检脚本

在仓库根目录执行：

```sh
python3 .agents/skills/review-cli-help/scripts/collect_help.py [参数]
```

| 参数 | 含义 | 默认值 |
| --- | --- | --- |
| `--check-only` | 只输出汇总，不打印每条命令的帮助正文 | 不启用 |
| `--lattice-bin <路径>` | `lattice` 二进制的路径 | 环境变量 `LATTICE_BIN` 的值；未设置时为仓库根目录下的 `target/debug/lattice` |
| `--daemon-bin <路径>` | `lattice-daemon` 二进制的路径 | 环境变量 `LATTICE_DAEMON_BIN` 的值；未设置时为仓库根目录下的 `target/debug/lattice-daemon` |
| `--no-daemon` | 不检查 `lattice-daemon` | 不启用 |

| 退出码 | 含义 |
| --- | --- |
| `0` | 没有错误项 |
| `1` | 至少有一个错误项 |
| `2` | 找不到二进制 |

**遍历范围**：从 `lattice --help` 起，递归发现全部子命令，再加上 `lattice-daemon`；启用 `--no-daemon` 时不加 `lattice-daemon`。

**输出**按以下顺序：
1. 每条命令的帮助正文，以 `=== <命令路径> --help ===` 分隔；启用 `--check-only` 时不输出。
2. 汇总，依次为：
   - 检查的命令数，即“共检查 N 条命令”；
   - `--json` 暴露矩阵：每条 `lattice` 命令的 `--json` 说明，隐藏时显示“（隐藏）”；
   - 全部占位符；
   - 错误项与复核项；
   - 最后一行：“自动化预检通过：……”或“自动化预检未通过：……”。

每条命令中出现以下任一情况，记为**错误项**：
- `--help` 或 `-h` 的退出码不是 `0`、写了 stderr，或两者的输出不一致；
- 没有首行中文摘要，或摘要末尾有 `。`；
- 出现以下任一片段：`Usage:`、`Commands:`、`Arguments:`、`Options:`、`Print help`、`Print version`、`For more information, try`、`[default:`、`[possible values:`、`[aliases:`、`[env:`、`说明：`、`[OPTIONS]`、`<COMMAND>`；
- 用法行的问题：没有 `用法：` 行；用法行不以命令路径开头；用法行中有全大写英文占位符（如 `<SESSION_ID>`）或含空格的占位符；
- 暴露了 `help` 子命令；
- 没有 `选项：` 段；
- `参数：`、`命令：`、`选项：` 段的条目末尾有 `。`；
- `参数：`、`选项：` 段的签名中有全大写英文占位符或含空格的占位符；
- 全局选项的位置或顺序不对：没有连续排在 `选项：` 段末尾，或顺序不是 `-j, --json`、`-v, --verbose`、`-h, --help`、`-V, --version`。`lattice-daemon` 不检查这一项。

首行摘要，或 `参数：`、`命令：`、`选项：` 段的说明中含括号，记为**复核项**。

**脚本不检查以下内容**，由工作流程第 4、5 步按规范 3、规范 4 审查：
- 措辞是否精简；
- 术语与占位符是否跨命令一致；
- `--json` 说明是否与实际输出一致；
- 注册表是否完整；
- 合同要求的说明是否齐全；
- 参数错误的输出。

### 3. 审查维度

| 维度 | 核对内容 | 判定依据 |
| --- | --- | --- |
| 措辞 | 摘要与选项说明直白简短；没有多余的括号与重复解释；没有把临时的实现限制写进通用帮助，例如只支持某个 provider | 规则源中的“单版精简中文” |
| 术语与占位符 | 对照预检汇总中的占位符：同一概念在所有命令中用同一个占位符；术语与术语表一致，不用标为 `_Avoid_` 的词 | 规则源中的“占位符与术语”；术语表 |
| `--json` 说明 | 对照预检汇总中的 `--json` 暴露矩阵：每条命令的说明（JSON、JSONL 流或混合）与该命令的实际输出一致；规则源列为不支持 `--json` 的命令显示“（隐藏）” | 规则源中的“`--json` 与全局选项” |
| 注册表 | 规则源“统一入口”一条要求同步更新的 `usage_for_path`、`json_support_for_path`、`help_hint_for_args` 覆盖全部子命令，没有已删除命令的条目；自定义值解析器的中文错误前缀已加入 `safe_validation_reason` | 规则源中的“统一入口” |
| 合同要求 | 规范 1 中读到的合同条款所规定的说明，出现在对应命令的帮助正文中 | 对应的合同条款 |

### 4. 参数错误

本节只用于 `lattice` 的命令；`lattice-daemon` 的参数错误按 [lattice-daemon 工作指引](../../../crates/lattice-daemon/AGENTS.md)核对。

1. 对每条要核对的命令，逐种构造以下输入：
   1. 缺少必需参数；
   2. 未知选项；
   3. 选项值不合法；
   4. 同时给出互相冲突的选项；
   5. 以上四种各加一次 `--json`；
   6. 把形似密钥的字符串（如 `sk-test-0123456789abcdef`）作为参数值，不加和加 `--json` 各执行一次。
2. 在仓库根目录，用第 2 步构建的 `target/debug/lattice`，按下面的形式执行每种输入，记录退出码、stdout 与 stderr：

   ```sh
   env -u XDG_STATE_HOME -u XDG_CONFIG_HOME -u XDG_RUNTIME_DIR -u DBUS_SESSION_BUS_ADDRESS \
     HOME="$(mktemp -d)" timeout 10 target/debug/lattice <输入> </dev/null
   ```

   这样执行，输入即使通过了解析，也不会连接或改动实际在用的后台与服务：
   - 临时的 `HOME` 下没有正在运行的后台，状态与配置都落在这个临时目录；
   - 去掉 `XDG_RUNTIME_DIR` 与 `DBUS_SESSION_BUS_ADDRESS` 后，`systemctl --user` 连不上当前用户的 systemd，`daemon start`、`restart`、`install` 操作不到实际的服务；
   - 标准输入为空，读取密钥的命令不会等待输入；
   - 命令 10 秒内没有结束时，`timeout` 结束它，退出码为 `124`。

   命令没有某种输入时，例如没有必需参数，跳过该种，并在核验范围中写明。
3. 退出码为 `2` 的输入是参数错误，其输出逐项对照规则源中的“错误脱敏”一条：
   - 文字写到哪个输出流，是否带 `错误：` 前缀与中文说明；
   - 指向哪条命令的 `--help`；
   - 加 `--json` 时的结构化输出；
   - 退出码；
   - 是否回显了原始输入或秘密。
4. 退出码为 `124` 的输入，说明命令在没有后台、标准输入为空时挂起，记入“必须修复”组并写明输入。
5. 其他退出码表示输入通过了解析，不是参数错误：只核对输出中没有回显原始输入或秘密，并在核验范围中写明该输入通过了解析。

### 5. 复验

在仓库根目录按顺序执行：

```sh
CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build -p lattice-cli -p lattice-daemon --bins
umask 0077 && TMPDIR=/tmp cargo test -p lattice-cli -p lattice-daemon
LATTICE_BIN="$PWD/target/debug/lattice" LATTICE_DAEMON_BIN="$PWD/target/debug/lattice-daemon" TMPDIR=/tmp cargo test -p lattice-system-harness --test fast_cli_help
python3 .agents/skills/review-cli-help/scripts/collect_help.py --check-only
```

- **环境要求**：
  - 第 2、3 条命令会绑定本地 Unix 套接字并启动子进程，在禁止这些操作的沙箱中执行会失败，需要在沙箱外执行；
  - 第 3 条的两个环境变量必须是绝对路径，未设置时 harness 直接报错。
- **通过条件**：四条命令都以退出码 `0` 结束，且最后一条输出“自动化预检通过”。

## 检查清单

- [ ] 已读完规范 1 的规则源，以及本次改动的命令涉及的合同条款
- [ ] 二进制在本次改动之后构建；预检脚本以退出码 `0` 或 `1` 运行完毕
- [ ] 每个错误项都已记入“必须修复”组
- [ ] 每个复核项都已判断：保留的写明了理由，其余已记入“建议精简”组
- [ ] 每条命令的帮助正文都按规范 3 的五个维度核对过
- [ ] 要核对参数错误的命令，都按规范 4 在临时 `HOME` 下逐种输入核对过；跳过的输入与通过解析的输入都已写明
- [ ] 任务要求修复时，规范 5 的复验全部通过
- [ ] 问题清单中的每个问题都写明了命令路径、原文与修改建议

## 输出

1. **问题清单**，分两组，每个问题写明命令路径、当前原文与修改建议：
   - **必须修复**：预检的错误项；违反规则源；与实现或合同不一致；参数错误的输出不符合“错误脱敏”。
   - **建议精简**：不必要的括号说明、过长的措辞、跨命令不统一的表述。
2. **核验范围**：
   - 检查的命令数，取预检汇总中的“共检查 N 条命令”；
   - 预检结果，即错误项与复核项的数量；
   - 核对过参数错误的命令，以及每条命令跳过的输入、通过了解析的输入。
3. **复验结果**：仅在修复时交付，写出规范 5 中每条命令的退出码与结论。

## 示例

| 不写 | 写 | 涉及的规范 |
| --- | --- | --- |
| `--session <SESSION_ID>  目标会话。` | `--session <会话ID>  目标会话` | 规范 2 的错误项：全大写英文占位符、条目末尾的 `。` |
| `--provider <provider>  模型提供方（目前只支持 openai）` | `--provider <provider>  模型提供方` | 规范 3 的“措辞”：不把临时的实现限制写进通用帮助 |
