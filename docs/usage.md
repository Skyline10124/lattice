---
status: active
---

# 使用说明

本文按任务列出 `lattice` 的常用命令。安装与第一次对话见 [README](../README.md#快速开始)；每条命令的完整参数见 `lattice <命令> --help`；命令的结果与退出码以[实现模块与公开操作](architecture/session/operations.md)为准，命令出错时按输出中的提示处理。

下文的 `$SESSION_ID`、`$TURN_ID` 取自 `--json` 输出中首条 `submit` 记录的 `session_id`、`turn_id`。

## 对话

```sh
# 新建会话：首次提交须指定 agent，可同时选择模型与推理档位
lattice run "概括这个项目的用途。" --agent reader
lattice --json session send "概括这个项目的用途。" --agent reader \
  --model anthropic/claude-sonnet-4-6 --effort high

# 在已有会话中继续；--agent、--nodes、--model、--effort 会先修改并保存会话设置
lattice run "继续检查测试入口。" --session "$SESSION_ID"
lattice run "换一个模型继续。" --session "$SESSION_ID" --model anthropic/claude-sonnet-4-6

# 附带图片，可重复，按给出顺序排在文本之后
lattice run "描述这张图。" --session "$SESSION_ID" --image ./screenshot.png

# 只写入输入或编辑上下文，不触发推理；随后按当前上下文触发一轮
lattice session feed "$SESSION_ID" "先写入一条待讨论笔记。" --channel cli/note
lattice session context-op "$SESSION_ID" --omit-node 4
lattice session trigger "$SESSION_ID" --expected-position 6
```

- 没有模型的 agent 新建出的是草稿会话：首次提交被拒后，对同一会话加上 `--model` 继续提交。
- `--expected-position` 要求会话当前位置仍是给定节点，位置已变化时提交被拒。

### 选用 CXP 节点

先启动要使用的 CXP 节点。每个节点在 `~/.lattice/nodes/<名字>.sock` 监听。会话选用节点后，模型可以通过 `act` 调用这些节点授予的操作。任一节点无法连接或核对失败时，后台拒绝本轮提交。

在 `~/.lattice/nodes.toml` 中设置新会话的[默认名单](architecture/cxp/gateway.md#默认名单)。文件或 `default` 缺失时，默认不选用节点。

```toml
default = ["lancet", "notes"]
```

`tui`、`run` 和 `session send` 都接受 `--nodes <名单>`。用逗号分隔节点名，最多 16 个，不可重复。显式给出名单时，新会话跳过默认名单，已有会话替换并保存名单。空字符串清空名单。省略时，已有会话保持原名单。

```sh
lattice tui --agent reader --nodes lancet,notes
lattice run "查看笔记。" --session "$SESSION_ID" --nodes notes
lattice session send "继续对话。" --session "$SESSION_ID" --nodes ""
```

## 找回、观察与用量

```sh
# 提交被中断、接受结果不明时，按首条 submit 记录中的 TurnId 找回
lattice --json session turn "$TURN_ID"
lattice session turn "$TURN_ID" --follow

# 查看发给模型的有效上下文、打开交互界面、查询用量
lattice session inspect "$SESSION_ID"
lattice tui "$SESSION_ID"
lattice session usage "$SESSION_ID"
```

找回规则见[请求身份与找回](architecture/session/recovery.md#请求身份与找回)。

## 退回、分叉与取消

```sh
lattice session list
lattice session log "$SESSION_ID"

# 退回到节点后提交，从该节点分叉，原分支保留；退回到 0 可改写第一条消息
lattice session rewind "$SESSION_ID" 2
lattice session send "从这里换一种思路继续。" --session "$SESSION_ID"

# 取消正在执行的一轮；在 run、session send 或 --follow 的终端中按 Ctrl+C 效果相同
lattice session cancel "$SESSION_ID"
```

执行者已经消失、会话留有未关闭的一轮时，直接向该会话发送新消息即可继续。

## 凭据与模型

```sh
lattice auth set anthropic          # 从无回显终端或标准输入录入 API key
lattice auth set vertex < client.json   # 录入 Google Desktop OAuth client JSON（含 project_id），也可在无回显终端逐项录入
lattice auth login chatgpt          # 以 ChatGPT 订阅登录
lattice auth login vertex           # 以 Vertex AI 独立 OAuth 登录
lattice auth status
lattice auth logout chatgpt
lattice auth logout vertex
lattice auth remove anthropic
lattice auth remove vertex

lattice models --provider anthropic
lattice models --provider vertex --auth
lattice models refresh
```

## 后台

[安装脚本](../README.md#安装)将 `lattice`、`lattice-daemon` 和 `lattice-act` 安装到同一目录（默认 `$HOME/.local/bin`），然后执行 `lattice daemon install`。

```sh
# 安装并启动用户级服务 lattice.service；注销后保持运行需开启 linger
lattice daemon install
loginctl enable-linger

lattice daemon status
lattice daemon start
lattice daemon restart
lattice daemon stop
```

升级二进制后执行 `lattice daemon restart`。会话库或 IM 台账需要升级时，命令列出升级计划并在终端中确认；在脚本中运行时加 `--upgrade-store`。升级规则见[格式升级](architecture/storage.md#格式升级)。

回退到旧二进制时，先停止服务，用升级前的副本替换对应文件，装回旧版本后再启动：

```sh
systemctl --user stop lattice
STATE="${XDG_STATE_HOME:-$HOME/.local/state}/lattice"
mv "$STATE/lattice.redb.v<原版本>.bak" "$STATE/lattice.redb"
mv "$STATE/im/ledger.v<原版本>.bak" "$STATE/im/ledger"   # 本次也升级了 IM 台账时
systemctl --user start lattice
```

开发调试时可以用独立状态根直接运行后台：

```sh
lattice-daemon --state-root /tmp/lattice-isolated-state
```

## Telegram 私聊

在 `[telegram]` 中加上 `nodes = ["notes"]` 可为新话题指定 CXP 节点。省略时用 `nodes.toml` 的默认名单，写 `nodes = []` 则不用节点。已有会话的名单保持不变。

```sh
# 1. 写入私有配置（目录 0700，文件 0600）
install -d -m 0700 ~/.lattice ~/.lattice/im
umask 077
cat > ~/.lattice/im/config.toml <<'EOF'
[telegram]
allowed_senders = [123456789]
workspace = "/abs/path/to/your/workspace"
agent = "reader"
EOF

# 2. 录入 Bot Token，保存后自动挂载 IM
lattice im auth set telegram

# 3. 查看凭据与挂载状态，手动重新加载配置
lattice im auth status
lattice daemon status
lattice im reload

# IM 台账版本过旧时，不停机原地升级并重新挂载
lattice im reload --upgrade-ledger

# 移除凭据并卸载 IM
lattice im auth remove telegram
```

在 `allowed_senders` 中账号的私聊窗口里，可以发送文字、图片、贴纸与相册，以及 `/help`、`/new`、`/status`、`/usage`、`/timezone`、`/cancel` 命令。网关的行为见 [IM 网关](architecture/im.md)。
