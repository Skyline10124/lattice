---
status: active
---

# 视图、慢观察者与历史查询

| 项 | 内容 |
| --- | --- |
| 目标 | 观察者最后持有的条目与关闭后用历史查询重读的一致；已保存的对话、生成中的文字、执行 outcome 与结局，各自的显示与失败边界互相独立 |
| 前提 | 显式启动自有后台（并发持有者用例在同一状态根并发启动多个 `lattice-daemon`）；多步 `Turn` 脚本（需要工具步骤的用例开启 `fake-tools` feature，配带 `lattice-server/test-fake-tools` 的 `lattice-daemon` 二进制并在启动后台前设置 `LATTICE_TEST_TOOLS`）：可区分的用户与模型消息、工具结果；模型流中正文与推理内容交错到达（含 OpenAI 兼容流）；包含一次可重试的尝试失败 |
| 相关测试 | `direct_background`：`slow_watcher_cannot_block_execution_and_converges_to_history`、`concurrent_lattice_daemon_has_one_owner_and_midway_watch_matches_history`、`long_session_pages_by_turn_and_rewind_replaces_the_path`、`a_live_new_turn_does_not_block_old_closed_observation`、`daemon_restart_reads_closed_result_without_resubmitting`；`direct_crash_barriers`：`slow_window_and_closed_snapshot_deliver_exact_history`；`pty_tui_smoke`：`pty_tui_smoke_runs_turn_and_quits_cleanly`、`pty_mid_model_reconnect_shows_new_suffix_before_completion`、`pty_stopped_attempt_partial_text_survives_retry_reconnect_and_reopen`；`direct_failures`：`direct_failure_disconnect_after_partial_token_commits_error`、`direct_failure_unconsumed_stream_text_survives_in_stopped_attempt_across_views`、`direct_failure_multi_attempt_partials_stay_distinct_and_project_context_rules` |

## 操作

1. 在 `Step` 中途、模型段中途，以及模型已输出说明文字而工具仍在执行时，分别开始观察或显式重启后台后重连；同一状态根并发启动多个 `lattice-daemon` 时确认恰好一个持有者就绪、其余以退出码 `3` 退出（标准错误附胜出者进程号）后再并发提交并中途观察。
2. 放慢一个观察者后继续读。断流场景用响应门控确认文本已由后台消费后才放行 EOF 或发送 SIGINT；预开的观察者读完初始头后暂停读取，停止收尾后排空，再新开观察者。
3. 用调度门控在关闭事务提交后、标记变化前开始推送。
4. `Turn` 关闭后 `rewind` 到较早的节点。
5. `Turn` 关闭（含显式重启后台）后用新客户端以历史查询重读同一会话，并跨页取回更早的轮。

## 断言

- 各种观察情况下，观察者最后持有的条目与重读结果一致；同一节点收到的值只前进。
- 生成中的文字与 Step parts 合并相邻同类后一致；重试的尝试按尝试边界重新开始，重试提示在条目中，实时与重开时相同。
- 工具执行中重连，仍显示模型已输出的说明文字；TUI 假工具回合按实际输出字节长度显示工具块，并与 `session turn --json` 读出的持久 Step、槽位结论一致。
- 慢观察者只少收中间版本，持久条目完整；慢读或断连时后台照常执行。预开后暂停读取的观察者可能收到内核 socket 缓冲中的 Text，允许为空或为 `unconsumed-partial` 的前缀；无条件断言持久尝试正文完整且不含推理和未完成调用。停止后新开的观察者与 `--follow --json` 必须零 Text，正文来自持久 entry；人类跟随输出完整正文及对应请求序号的不完整提示。
- CLI 多尝试正文与提示按请求顺序分隔，usage 与 cost 按尝试汇总。下一轮捕获请求在重试成功时只含完整回复，在最终失败时只含最后非空残片及转义中断标记，遵循[模型投影](../../../architecture/session/conversation.md#回放与跨-provider-投影)。
- TUI 等待重试时保留上一份正文，收到新正文后原位替换。失败详情关闭后、`/reconnect` 与重启后台后重开均只显示最后一份非空正文和带“回复不完整”的失败结局。`slow_window_and_closed_snapshot_deliver_exact_history` 另核对首次停止正文 `discarded partial`。
- 最后一步关闭时，观察者已有带 `TurnSummary` 的条目。
- `rewind` 后会话头标明路径已替换，随后是新路径上的条目。
- 历史查询的页边界落在完整轮次单元之前（紧邻 `Step 0` 之前的前置 `Input` / `ContextOp` 与该轮一并归入同一页），并由窗口会话头的 `has_older` 与 `history` 回复的 `has_more` 显式给出是否仍有更早历史。
- 记录各观察者收到的会话头、条目与生成中的文字，连接诊断、工具身份、推送序列与 `session turn --json` 重读结果。
- 收尾：解除推送 gate，关闭观察者；保留未完整的输出与清理诊断。
