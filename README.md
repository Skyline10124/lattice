# LATTICE

LATTICE 是围绕会话组织的大模型运行时，提供命令行和终端交互界面。

> **警告**：项目处于快速迭代阶段，接口、配置和实现仍会有破坏性调整，请勿用于生产环境。
>
> 本项目主要由 Code Agents 驱动，个人开发者实力有限，使用前风险自斟。

## 当前能力

- **会话管理**：查看历史、恢复对话、退回节点并分叉继续。
- **模型接入**：配置多种模型提供商、管理密钥与登录、选择推理档位。
- **文字与图片对话**：支持纯文字、单图和多图输入。
- **用量统计**：查看 token 用量与费用估算。
- **Telegram 接入**：通过 Telegram 私聊使用 LATTICE。

## 安装

安装最新 nightly：

```sh
curl -fsSL https://lattice.s0m3.com/install.sh | sh
```

升级时重新执行同一命令。

## 快速开始

### 1. 准备配置

在项目目录中创建一个 Agent：

```sh
mkdir -p .lattice/agents/reader
```

将以下内容保存为 `.lattice/agents/reader/agent.toml`：

```toml
schema_version = 1

[agent]
name = "reader"
model = "anthropic/claude-sonnet-4-6"

[prompt]
system = "请用中文回答，表达简洁准确。"
```

### 2. 配置模型凭据

录入 Anthropic API key：

```sh
lattice auth set anthropic
```

### 3. 开始对话

打开终端交互界面：

```sh
lattice tui --agent reader
```

也可以直接通过命令行提问：

```sh
lattice run "用三句话解释什么是大语言模型。" --agent reader
```

## 常用命令

| 操作 | 命令 |
| --- | --- |
| 查看帮助 | `lattice --help` |
| 查看模型 | `lattice models` |
| 恢复会话 | `lattice tui <会话ID>` |
| 查看历史 | `lattice session log <会话ID>` |
| 退回节点 | `lattice session rewind <会话ID> <节点序号>` |
| 查看用量 | `lattice session usage <会话ID>` |
| 查看后台状态 | `lattice daemon status` |

## 文档导航

| 内容 | 入口 |
| --- | --- |
| 完整文档 | [文档索引](docs/README.md) |
| 命令行使用 | [提交与找回](docs/development/scenarios/manual/submit-and-recover.md) |
| 历史与用量 | [查询与用量](docs/development/scenarios/manual/observe-and-usage.md) |
| Telegram 接入 | [Telegram 私聊接入与运维](docs/development/scenarios/manual/im-telegram.md) |
| 开发与贡献 | [Agent 工作指引](AGENTS.md) |

任务、问题与实现讨论在 GitHub Issues 和 PR 中进行。

## 许可证

本项目采用 [Apache-2.0](LICENSE) 许可证。
