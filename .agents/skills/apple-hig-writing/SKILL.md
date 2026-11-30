---
name: apple-hig-writing
description: >-
  按 Apple HIG 的 Writing 与 Alerts 规范，撰写和审查 LATTICE 面向用户的提示文字，包括 CLI 的人类可读输出、TUI 状态消息与 IM 回复。
  在新增或修改结果、错误、警告、提示与确认文字，或用户要求按 Apple 风格改写文案时使用。
---

# 按 Apple HIG 撰写提示文字

本技能把 Apple HIG 的 [Writing](https://developer.apple.com/design/human-interface-guidelines/writing) 与 [Alerts](https://developer.apple.com/design/human-interface-guidelines/alerts) 落到 LATTICE 的中文提示上，用法分三步：先定每条提示写什么，再定怎么写，最后按清单审查。以下规则均已由维护者确认。

## 适用范围

| 输出 | 位置 |
| --- | --- |
| CLI 人类可读的结果、错误、警告、提示与确认提示 | `crates/lattice-cli` |
| CLI 与 TUI 共用的提示文字 | `crates/lattice-local/src/display.rs` |
| TUI 状态消息与退出交接文字 | `crates/lattice-tui/src/connection.rs` |
| IM 回复 | `crates/lattice-im/src/command.rs`、`crates/lattice-im/src/reply.rs` |

新写或改动的提示按本技能书写；已有提示在改动时一并迁移。

## 一条提示的结构

HIG 的 alert 由标题、说明文字与按钮组成，在命令行输出中的对应如下：

| HIG | LATTICE | 规则 |
| --- | --- | --- |
| 标题 | 第一行 | 写清发生了什么；错误以 `错误：` 开头，警告以 `警告：` 开头 |
| 说明文字 | 后续各行 | 只写有用的内容，一行一件事 |
| 按钮 | 用户要执行的命令或选项 | 写出具体命令；不解释下一步本来就会出现的界面 |
| 作为安全默认的 Cancel | 确认提示 `[y/N]` | 改动数据的操作先确认，默认不执行 |
| 无 | 最后一行 `详细信息：` | 原始错误与诊断放在这一行，保持原文 |

补充提示以 `提示：` 开头，接在错误之后。

## 写什么

| 规则 | HIG 依据 | 做法 | 例 |
| --- | --- | --- | --- |
| 结果放第一行 | Put the most important information first | 成功时先说成功，过程中的插曲不写 | 连接中断但已升级时写“会话库已从版本 11 升级到版本 12” |
| 只写有用的信息 | Include informative text only if it adds value；Check each word | 只写用户据此能做决定或采取行动的内容；版本号等内部数据只在描述这次变化时写 | 不写“后台已在运行”“仍是版本 11”“无需重启后台” |
| 错误给出解决办法 | Write clear error messages | 写出要执行的命令或要加的选项 | “请执行 `lattice daemon restart` 检查会话库” |
| 不解释显而易见的下一步 | Avoid explaining alert buttons | 命令自己会给出的提示，不预先描述 | 不写“然后按提示操作” |
| 直接说明后果 | Be direct；avoid masking the severity | 写明数据是否改动、副本在哪里 | “会话库和已有的副本保持原样” |
| 只承诺做得到的结果 | Be clear | 命令不一定能完成的事，只描述现状 | 库低于 11 时 `restart` 无法升级，提示写“会话库格式过旧”，不写“请升级” |
| 按使用场景写 | Write for how people use each device | IM 用户多在手机上，写明在运行 LATTICE 的电脑上执行；IM 显示纯文本，命令不加反引号 | “会话库格式过旧，暂不可用，请在运行 LATTICE 的电脑上执行 lattice daemon restart” |
| 用日常说法 | Write for everyone；avoid jargon | 不用内部实现的词 | 不写“回执丢失”“转换链”“整库校验”“重新检查后确认” |

## 怎么写

| 规则 | 做法 | 例 |
| --- | --- | --- |
| 不用指代词 | 不用它、它们、你、我们、这个、这条、其中，换成名词或省略（HIG：Use possessive pronouns sparingly；avoid we） | “无法读取回答”“重新执行命令” |
| 完成状态用“已” | 句末不用“了”“着” | “与后台的连接已中断” |
| 否定用“未”“无法” | 不用“没有” | “会话库未升级” |
| 同一意思用同一说法 | 没有改动说“保持原样”；全体说“都”；版本比较说“过旧”“来自较新版本”，或“低于”“高于”（HIG：Build language patterns） | “所有副本都已保留” |
| 行末不加句号 | 同一行的几个短句用逗号连接，内容多时拆成几行；问号保留 | “会话库未升级，升级前无法使用会话” |
| 指令句式 | 用“请……”；有前提时用“若要……，请……” | “若要升级，请加上 `--upgrade-store` 重新执行命令” |
| 原文保留 | 命令、路径、选项、协议字段与原始错误保持原文；CLI 与 TUI 中命令加反引号 | “详细信息：session store recovery required” |

## 审查清单

- [ ] 第一行写清结果；成功时先说成功
- [ ] 每一行都回答“用户据此做什么”，回答不了的删去
- [ ] 错误给出具体命令或选项
- [ ] 不描述命令自己会给出的提示
- [ ] 写明数据是否改动、副本在哪里
- [ ] 不承诺命令做不到的结果
- [ ] 没有指代词、句末的“了”“着”与“没有”
- [ ] 同一意思在同一组提示中用同一说法
- [ ] 行末没有句号，问号保留
- [ ] IM 回复是纯文本，并写明在哪台电脑上执行
- [ ] 测试按整行断言新文字，避免旧文字的前缀被误匹配

## 示例：会话库升级提示

| 改写前 | 改写后 | 规则 |
| --- | --- | --- |
| “与后台的连接中断了，但重新检查后确认，会话库已从版本 11 升级到版本 12。按照升级计划，升级前的副本保存在：…/lattice.redb.v11.bak” | “会话库已从版本 11 升级到版本 12”<br>“升级前的副本已保存到：…/lattice.redb.v11.bak” | 结果放第一行；用日常说法；完成状态用“已” |
| “提示：会话库的格式版本为 10，比后台支持的版本 11 旧。请执行 `lattice daemon restart`，然后按提示操作。” | “提示：会话库格式过旧，请执行 `lattice daemon restart`” | 只写有用的信息；不解释显而易见的下一步；只承诺做得到的结果 |
| “警告：会话库已升级，但以下旧副本未能删除，你可以手动删除它们：” | “警告：以下旧副本未能删除：” | 只写有用的信息；不用指代词 |
| IM 对全部会话库错误都回复“会话库暂不可用” | “会话库格式过旧，暂不可用，请在运行 LATTICE 的电脑上执行 lattice daemon restart” | 错误给出解决办法；按使用场景写 |

## 范围之外

| 内容 | 规则所在 |
| --- | --- |
| `--help` 帮助文本与参数错误 | [review-cli-help](../review-cli-help/SKILL.md) 技能与 [lattice-cli 工作指引](../../../crates/lattice-cli/AGENTS.md#帮助与参数错误) |
| 文档正文 | [文档写作](../../../docs/governance/writing.md) |
| `--json` 输出、线上错误的 `message` 字段与日志 | 保持机器可读与原文，不按本技能改写 |
