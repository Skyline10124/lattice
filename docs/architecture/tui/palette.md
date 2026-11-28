---
status: active
---

# 配色与终端约定

> 所属领域：[TUI 交互与视觉](README.md)

TUI 面向支持真彩色和 UTF-8 的终端，直接使用下列 hex 与 Unicode 符号，不提供命名色或 ASCII 降级显示。配色分深色与浅色两套，启动时按终端背景选定其一，之后不再改变；渲染只按角色取色。两套取值都来自 [Cassette Futurism 配色资产](../../reference/cassette-futurism-palette.md)，TUI 实际用色由本节约定。

## 选定配色

进入备用屏幕、开始读取终端事件之前，TUI 按下面的顺序取第一个有结果的判定：

```text
if 环境变量 LATTICE_THEME 为 dark 或 light:      # 其他取值视为未设置
    按它选定
elif 终端在 100 ms 内应答 OSC 11 背景色查询:       # 查询后接 DA1，读到 DA1 应答即停止等待
    背景感知亮度 L* 高于 50 → 浅色，否则 → 深色
elif 环境变量 COLORFGBG 最后一段的 ANSI 色号为 0–15:
    7 与 9–15 → 浅色，其余 → 深色
else:
    深色
```

终端都会应答 DA1，因此不支持 OSC 11 的终端不必等到 100 ms，迟到的背景色应答也不会作为按键进入输入。

## 角色与取值

### 前景角色

| 前景角色 | 深色 | 浅色 | 用途 |
| --- | --- | --- | --- |
| User | iris-7 `#8695e3` | iris-10 `#4a54b2` | `USER` / `USER · <channel>` 标题 |
| Assistant | 终端默认前景色 | 终端默认前景色 | agent 标题、正文、输入、评论正文、Warn 正文和面板的标题与内容 |
| ToolOk | cyan-7 `#2ab0b0` | cyan-10 `#006f6f` | 成功勾号、diff 新增行 |
| ToolErr | signal-red-7 `#e8736c` | signal-red-10 `#b21823` | 失败符号、错误摘要、Error 级状态消息、ERROR 标题和 diff 删除行 |
| Warn | amber-7 `#d38926` | amber-10 `#885300` | WARN 标题 |
| DimMeta | warm-gray-8 `#857f78` | warm-gray-9 `#777068` | 状态、工具名、字节数、标题线与右端状态、Info 与释放后的 Warn 状态消息、启动横幅及 Markdown 的引用、链接 URL、分隔线、表格框线、代码块装饰线和 diff 头 |

### 填充面

| 填充面 | 深色 | 浅色 | 文字 |
| --- | --- | --- | --- |
| statusline | navy-11 `#2c4267` | navy-3 `#dee7f5` | 字段文字深色 warm-gray-6 `#b8b3ae`、浅色 warm-gray-10 `#665f58`；phase 见下表 |
| 评论锚点 | iris-12 `#1f254b` | iris-3 `#dfe5fe` | 文字保留原前景色 |
| 评论卡片 | warm-gray-12 `#2b2825` | warm-gray-2 `#f4f3f2` | 正文 Assistant，引文与右端状态 DimMeta |
| COMMENT 标签 | iris-9 `#5965ca` | iris-4 `#ccd5ff` | 加粗；深色 cream-2 `#f5f3ef`，浅色 iris-12 `#1f254b` |

| statusline phase | 深色 | 浅色 |
| --- | --- | --- |
| `stream` | iris-5 `#b8c4fa` | iris-10 `#4a54b2` |
| `cancel` | signal-red-6 `#f8958d` | signal-red-10 `#b21823` |
| `idle` | 与 statusline 字段文字相同 | 与 statusline 字段文字相同 |

正文默认使用 Assistant；成功、失败符号与工具元信息分别着色。界面角色中 amber 只用于 WARN 标题。前景角色限于上表六种，除上表填充面外不铺背景色。

两套取值满足的对比度（WCAG 相对亮度对比度）：

| 对象 | 下限 | 核对的背景 |
| --- | --- | --- |
| User、ToolOk、ToolErr、Warn | 4.5 | 深色 `#000000`、`#1e1e1e`、`#1c293e`（navy-12）、`#282c34`；浅色 `#ffffff`、`#fbfaf8`、`#fdf6e3`、`#eeeeee` |
| DimMeta 与代码高亮的各成分 | 3 | 同上 |
| statusline 字段文字与 phase | 4.5 | 所在配色的 statusline 底色 |
| COMMENT 标签文字 | 4.5 | 所在配色的标签底色 |
| 评论卡片中的 DimMeta | 3 | 所在配色的卡片底色 |

焦点所在处使用终端光标。启动时把光标设为闪烁块状，退出时恢复终端默认形状；不绘制软光标，也不设置光标颜色。终端实际背景与正文色由用户环境提供。

## 代码高亮配色

代码块的语法高亮独立于上述界面角色，可以使用配色资产中的全部颜色。高亮只标出少数帮助阅读结构的成分，其余代码使用终端默认前景色：

| 语法成分 | 深色 | 浅色 |
| --- | --- | --- |
| 正文：关键字、变量、函数调用、类型引用及未归类成分 | 终端默认前景色 | 终端默认前景色 |
| 字符串 | cyan-6 `#68c6c6` | cyan-9 `#008282` |
| 常量：数字、布尔值与内建常量 | purple-6 `#c1a6e3` | purple-9 `#8658b4` |
| 定义：函数、类型、模块等声明处的名称 | iris-6 `#a2b0f2` | iris-9 `#5965ca` |
| 注释 | amber-6 `#e4a65f` | amber-9 `#9f6200` |
| 标点 | warm-gray-7 `#a09a94` | warm-gray-8 `#857f78` |

代码高亮不使用 signal-red，红色保留给错误与 diff 删除行。

围栏信息串的第一个词按语法名或文件扩展名匹配语言，忽略大小写，如 `rust`、`rs`、`ts`、`yml`、`sh`；`diff` 始终按 [Markdown 正文](transcript.md#markdown-正文)中的行首规则着色。同一代码块按行序连续解析，跨行的块注释和多行字符串保持各自颜色。引号、注释符号和转义序列随所属的字符串或注释着色，不按标点处理；函数调用与类型引用不按定义着色。
