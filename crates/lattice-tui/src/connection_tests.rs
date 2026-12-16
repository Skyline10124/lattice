// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 视图推送、历史查询与回执的消费：条目按 NodeId 维护，状态消息按是否新到进入 Dock 或对话记录。
use super::fixtures::*;
use super::*;
use lattice_local::{CostEstimate, LocalErrorKind, SubcallStage, UsageCompleteness::*};

/// 结局行写 TurnId 的前 8 个字符。
fn closing_text(turn: TurnId) -> String {
    format!("turn {} 失败", &turn.to_string()[..8])
}

fn turn(n: u64) -> TurnId {
    numbered_turn(n)
}

fn block_id(app: &App, marker: &str) -> BlockId {
    app.blocks
        .entries
        .iter()
        .find(|entry| match &entry.block {
            Block::User(text) | Block::Assistant(text) => text.contains(marker),
            Block::HistoryAssistant(text) => text.text.contains(marker),
            _ => false,
        })
        .unwrap_or_else(|| panic!("no block with {marker}"))
        .id
}

fn docked(app: &App) -> String {
    app.dock
        .message()
        .map_or_else(String::new, |status| status.text.clone())
}

fn tool_states(app: &App) -> Vec<ToolState> {
    app.blocks
        .iter()
        .filter_map(|block| match block {
            Block::Tool { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn completed_warn_parks_in_dock_and_returns_once_to_transcript_on_escape() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    let mut completed = step(2, t, 0)
        .completed_attempt(1)
        .text("半截回答")
        .finished()
        .entry();
    if let ConversationEntry::Step { summary, .. } = &mut completed {
        summary.as_mut().unwrap().notice = Some(lattice_local::Notice {
            level: NoticeLevel::Warn,
            text: "模型达到输出上限，回复已截断".into(),
        });
    }
    app.apply_view(entry_update(completed.clone()));
    let status = app.dock.message().expect("完成警告应暂驻 Dock");
    let expected = format!(
        "turn {} 完成：模型达到输出上限，回复已截断",
        &t.to_string()[..8]
    );
    assert_eq!(status.level, NoticeLevel::Warn);
    assert_eq!(status.closing, Some((t, PublicTurnOutcome::Completed)));
    assert_eq!(status.text, expected);
    assert!(
        !transcript(&app)
            .lines()
            .any(|line| line.trim() == format!("✓ {expected}"))
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
    terminal
        .draw(|frame| crate::view::draw(frame, &mut app))
        .unwrap();
    let screen = buffer_text(terminal.backend().buffer());
    assert!(screen.lines().any(|line| line.contains("── WARN ──")));
    assert!(
        screen
            .lines()
            .any(|line| line.trim() == format!("✓ {expected}")),
        "{screen}"
    );
    app.apply_action(KeyAction::Clear);
    assert!(app.dock.shows_input());
    assert_eq!(
        transcript(&app)
            .lines()
            .filter(|line| line.trim() == format!("✓ {expected}"))
            .count(),
        1
    );
    app.apply_view(entry_update(completed));
    assert!(app.dock.message().is_none(), "重复条目不应再次暂驻");
    assert_eq!(
        transcript(&app)
            .lines()
            .filter(|line| line.trim() == format!("✓ {expected}"))
            .count(),
        1
    );

    let mut clean = test_app(true);
    open_view(
        &mut clean,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    clean.apply_view(entry_update(
        step(2, t, 0)
            .completed_attempt(1)
            .text("完整回答")
            .finished()
            .entry(),
    ));
    assert!(
        clean.dock.message().is_none(),
        "无 notice 的完成直接进入对话记录"
    );
}

#[test]
fn entries_replace_by_node_in_place_and_new_ones_append() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    app.apply_view(text(2, 0, 0, &[("draft answer", false)]));
    let draft = block_id(&app, "draft answer");
    app.push_status(status(NoticeLevel::Info, "between"));
    let closed = || {
        step(2, t, 0)
            .text("draft answer final")
            .tool(1, true)
            .completed_attempt(1234)
            .continued()
            .entry()
    };
    app.apply_view(LocalUpdate::Head(head(3, Some(t), true)));
    app.apply_view(entry_update(closed()));
    app.apply_view(entry_update(step(3, t, 1).sent().entry()));
    app.apply_view(text(3, 0, 0, &[("second step", false)]));
    // 同一节点再推一次（例如推送读到了多一次提交）：显示不变。
    app.apply_view(entry_update(closed()));
    assert_eq!(transcript(&app).matches("prompt").count(), 1);
    assert_eq!(transcript(&app).matches("draft answer").count(), 1);
    assert_eq!(
        block_id(&app, "draft answer final"),
        draft,
        "同一 NodeId 原位替换，块身份不变"
    );
    // 状态消息出现后不移动：第 2 步原位更新，第 3 步接在提示之后。
    assert!(row(&app, "draft answer final") < row(&app, "between"));
    assert!(row(&app, "between") < row(&app, "second step"));
    assert_eq!(
        app.current_head().model.as_ref().map(ModelId::as_str),
        Some("model-a")
    );
    assert_eq!(
        app.current_head().provider.as_ref().map(ProviderId::as_str),
        Some("openai")
    );
    assert_eq!(app.context_tokens, Some(1234));
    assert_eq!(app.turn_usage.as_ref().unwrap().attempts, 2);
    assert_eq!(app.turn_usage.as_ref().unwrap().input.known, Some(1234));
    assert!(!app.turn_usage.as_ref().unwrap().input.complete);
    assert_eq!(app.turn_usage.as_ref().unwrap().partial_attempts, 2);
    let mut cache_only = step(3, t, 1).completed_attempt(0).entry();
    if let ConversationEntry::Step { step, .. } = &mut cache_only {
        let usage = serde_json::from_value(serde_json::json!({"input":null,"cache_read":5,"cache_write":null,"output":null,"reasoning":null})).unwrap();
        step.attempts[0].usage = usage;
    }
    app.apply_view(entry_update(cache_only));
    assert_eq!(
        app.context_tokens, None,
        "最近报告的输入与输出均未知时不回退到旧上下文"
    );
}

#[test]
fn metering_rebuilds_from_initial_entries_and_rewind_but_not_older_turns() {
    use serde_json::json;
    let mut app = test_app(true);
    let current = step(4, turn(2), 0)
        .turn_ordinal(2)
        .completed_attempt(0)
        .metering(
            json!({"input":900,"output":90,"cache_read":600}),
            Complete,
            Some((0.03, true)),
        )
        .finished()
        .entry();
    app.begin_view();
    app.apply_view(LocalUpdate::Head(head(4, Some(turn(2)), false)));
    app.apply_view(entry_update(user(3, turn(2), 2, "recent")));
    assert!(
        app.turn_usage.is_none(),
        "初始条目尚未到齐，不能显示无请求或完整小计"
    );
    app.apply_view(entry_update(current.clone()));
    let original = app.turn_usage.clone().unwrap();
    assert_eq!(original.attempts, 1);
    assert_eq!(original.input.known, Some(900));
    assert_eq!(app.context_tokens, Some(990));

    let older = step(2, turn(1), 0)
        .completed_attempt(0)
        .metering(
            json!({"input":300,"output":30}),
            Complete,
            Some((0.02, true)),
        )
        .finished()
        .entry();
    app.apply_older(
        OlderRequest {
            session_id: sid(),
            before: NodeId(3),
            epoch: app.epoch,
        },
        Ok(LocalHistory {
            entries: vec![user(1, turn(1), 1, "older"), older.clone()],
            has_more: false,
        }),
    );
    assert_eq!(app.turn_usage.as_ref(), Some(&original));
    assert_eq!(app.context_tokens, Some(990));

    open_view(
        &mut app,
        head(4, Some(turn(2)), false),
        vec![
            user(1, turn(1), 1, "older"),
            older.clone(),
            user(3, turn(2), 2, "recent"),
            current,
        ],
    );
    assert_eq!(
        app.turn_usage.as_ref(),
        Some(&original),
        "重连从初始条目重建"
    );
    app.apply_view(LocalUpdate::Head(SessionHead {
        path_replaced: true,
        ..head(2, Some(turn(1)), false)
    }));
    assert!(app.turn_usage.is_none());
    assert_eq!(app.context_tokens, None);
    app.apply_view(entry_update(user(1, turn(1), 1, "older")));
    assert!(app.turn_usage.is_none());
    app.apply_view(entry_update(older));
    assert_eq!(app.turn_usage.as_ref().unwrap().input.known, Some(300));
    assert_eq!(app.context_tokens, Some(330));

    // 退回到仅有 Input 节点（无 Step）时，当前路径上没有任何轮次，turn_usage 为空。
    app.apply_view(LocalUpdate::Head(SessionHead {
        path_replaced: true,
        ..head(1, None, false)
    }));
    app.apply_view(entry_update(user(1, turn(1), 1, "older")));
    assert!(app.turn_usage.is_none());
    assert_eq!(app.context_tokens, None);

    // 退回到尚无任何尝试的 Step 0 时，turn_usage 为 0 次尝试的精确零费用汇总。
    app.apply_view(LocalUpdate::Head(SessionHead {
        path_replaced: true,
        ..head(2, Some(turn(1)), false)
    }));
    app.apply_view(entry_update(user(1, turn(1), 1, "older")));
    app.apply_view(entry_update(step(2, turn(1), 0).entry()));
    let empty = app.turn_usage.as_ref().unwrap();
    assert_eq!(empty.attempts, 0);
    assert_eq!(
        empty.cost.known,
        Some(CostEstimate {
            usd: 0.0,
            exact: true
        })
    );
    assert_eq!(app.context_tokens, None);
    app.apply_view(LocalUpdate::Head(SessionHead {
        path_replaced: true,
        ..head(0, None, false)
    }));
    assert!(app.turn_usage.is_none());
}

#[test]
fn context_uses_the_latest_normalized_report_without_overflow_or_fallback() {
    use serde_json::json;
    let mut app = test_app(true);
    let id = turn(1);
    open_view(
        &mut app,
        head(3, Some(id), true),
        vec![
            user(1, id, 1, "prompt"),
            step(2, id, 0).completed_attempt(1234).continued().entry(),
            step(3, id, 1).sent().entry(),
        ],
    );
    for (usage, context) in [
        (json!({"input":7}), Some(7)),
        (json!({"cache_read":5}), None),
        (json!({"input":u64::MAX,"output":1}), None),
    ] {
        app.apply_view(entry_update(
            step(3, id, 1)
                .completed_attempt(0)
                .metering(usage, Partial, None)
                .entry(),
        ));
        assert_eq!(app.context_tokens, context);
    }
    app.apply_view(entry_update(step(3, id, 1).sent().entry()));
    assert_eq!(
        app.context_tokens,
        Some(1234),
        "没有报告的在途尝试不替换最近报告"
    );
}

#[test]
fn own_submission_shows_derived_wait_hint_until_entries_arrive_with_node_titles() {
    let mut app = test_app(true);
    open_view(&mut app, head(0, None, false), Vec::new());
    app.input.set_text("hello there");
    let req = app.submit().expect("空闲提交应返回请求");
    assert_eq!(req.trigger_channel, Channel::parse("tui").unwrap());
    assert_eq!(req.expected_position, Some(NodeId(0)));
    assert_eq!(req.inputs.len(), 1);
    assert_eq!(req.inputs[0].channel, Channel::parse("tui").unwrap());
    assert!(
        req.inputs[0].parts
            == [UserInputPart::Text {
                text: "hello there".into()
            }]
    );
    assert_eq!(req.session, sid());
    assert_eq!(req.workspace, Path::new("/nonexistent-tui-test-workspace"));
    assert_eq!(req.expected_settings, Some(settings_version(0x11)));
    let (t, session) = app.submission_identity().unwrap();
    assert_eq!(req.turn_id, t);
    assert_eq!(session, sid());
    // A1：不插乐观 USER 块，仅从状态派生“正在提交请求…”并维持 owners 与 lines 一一对应。
    let waiting = crate::view::render_transcript(&app, 80);
    assert_eq!(waiting.lines.len(), waiting.owners.len());
    assert!(
        waiting
            .owners
            .iter()
            .any(|pos| pos.id == BlockId::SubmissionWait),
        "等待回执期间应存在 SubmissionWait 虚拟块"
    );
    let shown_wait = transcript(&app);
    assert!(shown_wait.contains("正在提交请求…"), "{shown_wait}");
    assert!(
        !shown_wait.contains("── USER "),
        "未落盘前不得渲染乐观 USER 块"
    );
    app.push_status(status(NoticeLevel::Info, "after submit"));
    app.apply_submission(receipt(t, accepted(t)));
    let synced_wait = crate::view::render_transcript(&app, 80);
    assert_eq!(synced_wait.lines.len(), synced_wait.owners.len());
    let shown_accepted = transcript(&app);
    assert!(
        shown_accepted.contains("请求已接受，等待对话同步…"),
        "接受后条目未到时应显示等待对话同步提示：{shown_accepted}"
    );
    assert_eq!(app.phase, TurnPhase::Streaming, "会话头指向它之前仍在运行");
    app.apply_view(LocalUpdate::Head(head(2, Some(t), true)));
    app.apply_view(entry_update(user(1, t, 7, "hello there")));
    assert!(
        transcript(&app).contains("请求已接受，等待对话同步…"),
        "仅收到 Input 而 Step 未到时仍应保留同步提示"
    );
    app.apply_view(entry_update(step(2, t, 0).turn_ordinal(7).sent().entry()));
    let final_t = crate::view::render_transcript(&app, 80);
    assert_eq!(final_t.lines.len(), final_t.owners.len());
    assert!(
        !final_t
            .owners
            .iter()
            .any(|pos| pos.id == BlockId::SubmissionWait),
        "Step 0 到达后应自动消失等待提示"
    );
    let shown = transcript(&app);
    assert_eq!(shown.matches("hello there").count(), 1, "{shown}");
    let user_line = shown
        .lines()
        .find(|line| line.contains("── USER "))
        .expect("应渲染持久化 USER 标题线");
    assert!(
        user_line.ends_with("@1 ──"),
        "USER 标题线应标注 @1：{user_line}"
    );
    let assistant_line = shown
        .lines()
        .find(|line| line.contains("── unused "))
        .expect("应渲染助手标题线");
    assert!(
        assistant_line.ends_with("@2 ──"),
        "助手标题线应标注 @2：{assistant_line}"
    );
    assert_eq!(shown.matches("── unused ").count(), 1);
}

#[test]
fn own_submission_stays_busy_until_its_head_is_confirmed() {
    let mut app = test_app(true);
    let a = turn(1);
    open_view(
        &mut app,
        head(2, Some(a), false),
        vec![
            user(1, a, 1, "first"),
            step(2, a, 0).text("done").finished().entry(),
        ],
    );
    app.input.set_text("second");
    app.submit().unwrap();
    let (b, _) = app.submission_identity().unwrap();
    app.input.set_text("next");
    assert!(app.submit().is_none(), "运行中 Enter 不能提交");
    assert_eq!(app.input.text(), "next", "运行中阻止提交应保留输入");
    assert_eq!(app.dock.message(), None, "挡下提交不弹出 Dock 消息");
    assert_eq!(app.submit_blocked, Some(crate::app::SubmitBlock::Running));
    app.apply_submission(receipt(b, accepted_at(b, &[3], 4)));
    let busy = |app: &mut App, when: &str| {
        assert_eq!(app.phase, TurnPhase::Streaming, "{when}");
        assert!(
            app.submit().is_none(),
            "{when}: 不能凭上一轮的完成提交新消息"
        );
        app.dock.release();
    };
    // B 的会话头已到、当前位置的条目未到：已确认的会话头仍是已完成的 A。
    app.apply_view(LocalUpdate::Head(head(4, Some(b), true)));
    busy(&mut app, "会话头未确认");
    // 只有 Input 到达时仍等会话头确认。
    app.apply_view(entry_update(user(3, b, 2, "second")));
    busy(&mut app, "只有 Input");
    app.apply_action(KeyAction::CancelOrClear);
    assert_eq!(app.cancel_requested.take(), Some(CancelTarget::Own));
    app.apply_view(entry_update(step(4, b, 0).turn_ordinal(2).sent().entry()));
    assert_eq!(app.input.text(), "next");
}

#[test]
fn a_new_view_rejudges_the_accepted_turn_it_was_waiting_for() {
    let mut app = test_app(true);
    open_view(&mut app, head(2, Some(turn(1)), false), turns(1..=1));
    app.input.set_text("mine");
    app.submit().unwrap();
    let (mine, _) = app.submission_identity().unwrap();
    app.apply_submission(receipt(mine, accepted_at(mine, &[3], 4)));
    assert_eq!(app.phase, TurnPhase::Streaming, "会话头指向它之前仍在运行");
    // 重连时这一轮已不在新窗口里：会话头在别的轮，例如它之后又跑了十轮以上。
    open_view(&mut app, head(24, Some(turn(12)), false), turns(3..=12));
    assert_eq!(app.phase, TurnPhase::Idle);
    // 接受回执晚于新视图开始时，初始内容可能读于接受之前，仍等会话头。
    app.input.set_text("next");
    app.submit().unwrap();
    let (next, _) = app.submission_identity().unwrap();
    app.begin_view();
    app.apply_submission(receipt(next, accepted_at(next, &[25], 26)));
    app.apply_view(LocalUpdate::Head(head(24, Some(turn(12)), false)));
    for entry in turns(3..=12) {
        app.apply_view(entry_update(entry));
    }
    assert_eq!(app.phase, TurnPhase::Streaming);
}

#[test]
fn rejected_submission_leaves_no_phantom_user_block_and_other_turn_uses_node_title() {
    let mut app = test_app(true);
    open_view(&mut app, head(2, Some(turn(1)), false), turns(1..=1));
    // 其他客户端的一轮已开始、会话头尚未确认时，本客户端照常提交，随后被拒。
    let other = turn(2);
    app.apply_view(LocalUpdate::Head(head(4, Some(other), true)));
    app.apply_view(entry_update(user(3, other, 2, "other prompt")));
    app.input.set_text("mine");
    app.submit().unwrap();
    let (mine, _) = app.submission_identity().unwrap();
    app.apply_view(entry_update(
        step(4, other, 0)
            .turn_ordinal(2)
            .text("other answer")
            .entry(),
    ));
    app.apply_submission(receipt(
        mine,
        SubmissionResult::Rejected {
            error: local_error(LocalErrorKind::Busy, "session is busy"),
        },
    ));
    let shown = transcript(&app);
    assert!(
        !shown.contains("mine"),
        "被拒提交不得残留幽灵用户块：{shown}"
    );
    assert_eq!(app.input.text(), "mine", "输入区应归还原输入");
    assert!(
        shown
            .lines()
            .any(|line| line.starts_with("── unused ") && line.ends_with("@4 ──")),
        "其他客户端轮次的助手标题线应标注 @4：{shown}"
    );
}

#[test]
fn unknown_submission_is_dropped_once_the_result_is_definite() {
    let handoff = |id, result| DetachReport {
        session_id: sid(),
        turn_id: Some(id),
        submission: Some(SubmissionReceipt {
            turn_id: id,
            result,
            recovered: false,
        }),
        submission_diagnostic: None,
        cancel: None,
        cancel_error: None,
        head: None,
        summary: None,
    };
    for how in 0..4 {
        let mut app = test_app(true);
        open_view(&mut app, head(2, Some(turn(1)), false), turns(1..=1));
        app.input.set_text("mine");
        app.submit().unwrap();
        let (id, _) = app.submission_identity().unwrap();
        app.apply_submission(receipt(id, SubmissionResult::Unknown { error: None }));
        assert!(app.unknown_submission.is_some());
        match how {
            0 => app.apply_submission(receipt(id, accepted_at(id, &[3], 4))),
            1 => {
                app.apply_view(entry_update(user(3, id, 2, "mine")));
                app.apply_view(entry_update(step(4, id, 0).turn_ordinal(2).sent().entry()));
            }
            2 => app.apply_handoff(handoff(id, accepted_at(id, &[3], 4))),
            _ => app.apply_handoff(handoff(
                id,
                SubmissionResult::Rejected {
                    error: local_error(LocalErrorKind::Busy, "busy"),
                },
            )),
        }
        assert!(app.unknown_submission.is_none(), "{how}");
    }
}

#[test]
fn new_view_and_path_replacement_discard_entries_but_keep_statuses() {
    let mut app = test_app(true);
    let (a, b) = (turn(1), turn(2));
    open_view(&mut app, head(2, Some(a), false), turns(1..=1));
    app.push_status(status(NoticeLevel::Info, "kept status"));
    app.input.set_text("rejected input");
    app.submit().unwrap();
    let (rejected, _) = app.submission_identity().unwrap();
    app.apply_submission(receipt(
        rejected,
        SubmissionResult::Rejected {
            error: local_error(LocalErrorKind::Busy, "session is busy"),
        },
    ));
    assert_eq!(app.input.text(), "rejected input");
    app.input.clear();
    let replaced = SessionHead {
        path_replaced: true,
        ..head(4, Some(b), true)
    };
    app.apply_view(LocalUpdate::Head(replaced));
    app.apply_view(entry_update(user(3, b, 1, "new prompt")));
    app.apply_view(entry_update(step(4, b, 0).sent().entry()));
    app.apply_view(text(4, 0, 0, &[("partial", false)]));
    let shown = transcript(&app);
    assert!(
        !shown.contains("prompt-1")
            && !shown.contains("answer-1")
            && !shown.contains("rejected input"),
        "{shown}"
    );
    for kept in ["kept status", "new prompt", "partial"] {
        assert_eq!(shown.matches(kept).count(), 1, "{kept}: {shown}");
    }
    // 重新开始 watch：生成中的文字随旧条目丢弃，等新视图从头给出。
    open_view(
        &mut app,
        head(4, Some(b), true),
        vec![user(3, b, 1, "new prompt"), step(4, b, 0).sent().entry()],
    );
    let shown = transcript(&app);
    assert!(!shown.contains("partial"), "{shown}");
    for kept in ["kept status", "new prompt"] {
        assert_eq!(shown.matches(kept).count(), 1, "{kept}: {shown}");
    }
    assert!(row(&app, "kept status") < row(&app, "new prompt"));
}

/// 打开第 3、4 轮并翻到顶部；返回发出的历史查询。
fn scrolled_to_top(app: &mut App) -> OlderRequest {
    app.term_width = 80;
    app.term_height = 12;
    let mut h = head(8, Some(turn(4)), false);
    h.has_older = Some(true);
    open_view(app, h, turns(3..=4));
    for _ in 0..20 {
        app.apply_action(KeyAction::ScrollPageUp);
        if let Some(request) = app.older_request.take() {
            return request;
        }
    }
    panic!("翻到顶部且 has_older 为真时应查询更早历史");
}

fn top_line(app: &mut App) -> String {
    app.prepare_transcript();
    crate::view::transcript_lines(app, 80)[app.viewport.scroll()].to_string()
}

#[test]
fn older_turns_insert_before_the_earliest_turn_and_keep_the_view() {
    let mut app = test_app(true);
    let request = scrolled_to_top(&mut app);
    assert_eq!(request.before, NodeId(5), "以已装入的最早条目节点为 before");
    assert_eq!(request.session_id, sid());
    let top = top_line(&mut app);
    app.apply_older(
        request,
        Ok(LocalHistory {
            entries: turns(1..=2),
            has_more: false,
        }),
    );
    assert_eq!(top_line(&mut app), top, "视图停在原来看到的内容上");
    assert!(row(&app, "prompt-1") < row(&app, "answer-2"));
    assert!(row(&app, "answer-2") < row(&app, "prompt-3"));
    // 查询带来的结局不是新消息，直接进对话记录。
    assert!(app.dock.message().is_none(), "{}", docked(&app));
    assert_eq!(transcript(&app).matches(" 失败").count(), 4);
    for _ in 0..20 {
        app.apply_action(KeyAction::ScrollPageUp);
    }
    assert_eq!(app.older_request, None, "has_more 为假后不再查询更早历史");
    // 会话中途非替换的增量会话头（has_older: Some(true) 或 None）不得覆盖已翻到底的 has_older = false。
    app.apply_view(LocalUpdate::Head(SessionHead {
        has_older: Some(true),
        ..head(8, Some(turn(4)), false)
    }));
    for _ in 0..5 {
        app.apply_action(KeyAction::ScrollPageUp);
    }
    assert_eq!(
        app.older_request, None,
        "非替换重读不得将已翻到头的 has_older 改回 true"
    );
}

#[test]
fn older_turns_keep_the_view_on_the_turns_below_the_banner_and_a_leading_status() {
    let mut app = test_app(true);
    app.show_banner();
    app.push_status(status(NoticeLevel::Info, "leading status"));
    let request = scrolled_to_top(&mut app);
    assert_eq!(app.focus, Focus::Dock);
    // 产品中翻到顶部时第 0 行总是横幅；插入点在横幅与前置状态消息之后。
    assert!(top_line(&mut app).contains("LATTICE"));
    let below = row(&app, "leading status") + 1;
    let screen = |app: &mut App| {
        app.prepare_transcript();
        let height = app.transcript_height(crate::view::transcript_lines(app, 80).len());
        crate::view::transcript_lines(app, 80)
            .iter()
            .skip(app.viewport.scroll())
            .take(height)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let before = screen(&mut app);
    assert!(below < before.len(), "第 3 轮的开头在屏幕上：{before:#?}");
    app.apply_older(
        request,
        Ok(LocalHistory {
            entries: turns(1..=2),
            has_more: false,
        }),
    );
    // 原来看到的第 3 轮仍在屏幕上同一位置；横幅仍在对话记录最上方，翻到顶部才看得到。
    assert_eq!(screen(&mut app)[below..], before[below..]);
    assert!(row(&app, "leading status") < row(&app, "prompt-1"));
    assert!(row(&app, "LATTICE") < row(&app, "leading status"));
}

#[test]
fn older_turns_failure_warns_and_requeries_on_the_next_top() {
    let mut app = test_app(true);
    let request = scrolled_to_top(&mut app);
    app.apply_older(
        request,
        Err(local_error(
            LocalErrorKind::StoreUnavailable,
            "history read failed",
        )),
    );
    let warn = app.dock.message().unwrap();
    assert_eq!(warn.level, NoticeLevel::Warn);
    assert!(warn.text.contains("history read failed"), "{}", warn.text);
    assert_eq!(app.older_request, None, "失败后不自动重查");
    app.apply_action(KeyAction::Clear);
    app.apply_action(KeyAction::ScrollPageUp);
    assert_eq!(app.older_request, Some(request), "下次翻到顶部时重新查询");
}

#[test]
fn older_turns_arriving_after_path_replacement_are_dropped() {
    let mut app = test_app(true);
    let request = scrolled_to_top(&mut app);
    app.apply_view(LocalUpdate::Head(SessionHead {
        path_replaced: true,
        has_older: Some(true),
        ..head(8, Some(turn(4)), false)
    }));
    for entry in turns(3..=4) {
        app.apply_view(entry_update(entry));
    }
    app.apply_older(
        request,
        Ok(LocalHistory {
            entries: turns(1..=2),
            has_more: false,
        }),
    );
    assert!(!transcript(&app).contains("prompt-1"));
    for _ in 0..20 {
        app.apply_action(KeyAction::ScrollPageUp);
    }
    let again = app.older_request.expect("新路径照常往上翻");
    assert_ne!(again.epoch, request.epoch);
}

#[test]
fn older_turns_arriving_while_a_new_head_is_pending_are_already_ended() {
    let mut app = test_app(true);
    let request = scrolled_to_top(&mut app);
    // 新一轮的会话头已到、当前位置的条目未到时，查询带来一轮执行者已消失、最后一步未关闭的旧轮。
    app.apply_view(LocalUpdate::Head(head(10, Some(turn(5)), true)));
    app.apply_older(
        request,
        Ok(LocalHistory {
            entries: vec![user(1, turn(1), 1, "prompt-1"), step(2, turn(1), 0).entry()],
            has_more: false,
        }),
    );
    // 会话头随当前位置的条目确认后，旧轮的结局仍不是新消息。
    app.apply_view(entry_update(user(9, turn(5), 5, "prompt-5")));
    app.apply_view(entry_update(
        step(10, turn(5), 0).turn_ordinal(5).sent().entry(),
    ));
    assert!(app.dock.message().is_none(), "{}", docked(&app));
}

#[test]
fn generating_text_is_replaced_by_the_entry_and_restarts_on_retry() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    // reasoning 不显示，但计入续发的字节位置。
    app.apply_view(text(2, 0, 0, &[("Hel", false), ("think", true)]));
    app.apply_view(text(2, 0, 8, &[("lo", false)]));
    let shown = transcript(&app);
    assert!(
        shown.contains("Hello") && !shown.contains("think"),
        "{shown}"
    );
    app.push_status(status(NoticeLevel::Info, "after text"));
    let retrying = || step(2, t, 0).retried("info", "HTTP 429").partial("Hello");
    app.apply_view(LocalUpdate::Head(head(2, Some(t), true)));
    app.apply_view(entry_update(retrying().sent().entry()));
    assert!(
        transcript(&app).contains("Hello"),
        "新请求输出首字前保留已保存的正文"
    );
    app.apply_view(text(2, 1, 0, &[("New", false)]));
    app.apply_view(text(2, 1, 3, &[(" answer", false)]));
    assert!(
        row(&app, "New answer") < row(&app, "after text"),
        "显示在所属 Step 的位置"
    );
    app.apply_view(entry_update(
        retrying()
            .completed_attempt(10)
            .text("New answer")
            .finished()
            .entry(),
    ));
    app.apply_view(text(2, 1, 10, &[("!", false)]));
    let shown = transcript(&app);
    assert_eq!(shown.matches("New answer").count(), 1, "{shown}");
    assert!(
        !shown.contains("New answer!") && !shown.contains("Hello"),
        "{shown}"
    );
    assert!(row(&app, "New answer") < row(&app, "after text"));
}

#[test]
fn retries_stay_quiet_and_only_fresh_failures_show_details() {
    let mut app = test_app(true);
    let (a, b) = (turn(1), turn(2));
    let running = |retries: &[(&str, &str)]| {
        let mut step = step(4, b, 0).turn_ordinal(2);
        for (level, text) in retries {
            step = step.retried(level, text);
        }
        step
    };
    open_view(
        &mut app,
        head(4, Some(b), true),
        vec![
            user(1, a, 1, "first"),
            step(2, a, 0)
                .retried("warn", "old retry")
                .completed_attempt(1)
                .text("first answer")
                .stopped("failed")
                .entry(),
            user(3, b, 2, "second"),
            running(&[("warn", "initial retry")]).sent().entry(),
        ],
    );
    assert!(
        app.dock.message().is_none(),
        "初始条目中的提示与结局不打断输入"
    );
    let shown = transcript(&app);
    assert!(shown.contains(&closing_text(a)));
    assert!(
        !shown.contains("retry") && !shown.contains("provider failure"),
        "{shown}"
    );
    let retries = [
        ("warn", "initial retry"),
        ("info", "info retry"),
        ("error", "fresh retry"),
    ];
    app.apply_view(LocalUpdate::Head(head(4, Some(b), true)));
    app.apply_view(entry_update(running(&retries).sent().entry()));
    assert!(app.dock.shows_input());
    assert!(!transcript(&app).contains("retry"));
    app.apply_view(entry_update(
        running(&retries)
            .completed_attempt(1)
            .text("second answer")
            .stopped("failed")
            .entry(),
    ));
    assert!(docked(&app).contains("失败：provider failure"));
    assert!(!docked(&app).contains("回复不完整"));
    assert!(!transcript(&app).contains(&closing_text(b)));
    app.apply_action(KeyAction::Clear);
    assert!(row(&app, "second answer") < row(&app, &closing_text(b)));
    let shown = transcript(&app);
    assert!(
        !shown.contains("provider failure") && !shown.contains("回复不完整"),
        "{shown}"
    );
    assert!(!shown.contains("retry"));
}

#[test]
fn reconnect_keeps_shown_content_until_the_first_initial_entry() {
    let mut app = test_app(true);
    let (a, b) = (turn(1), turn(2));
    let mut entries = turns(1..=1);
    entries.push(user(3, b, 2, "second"));
    entries.push(step(4, b, 0).sent().entry());
    open_view(&mut app, head(4, Some(b), true), entries);
    app.apply_view(text(4, 0, 0, &[("partial", false)]));
    // 重连后只收到会话头就断开：已显示的条目、结局与生成中的文字保留。
    app.begin_view();
    app.apply_view(LocalUpdate::Head(head(4, Some(b), true)));
    app.apply_view(LocalUpdate::Connection {
        status: ConnectionStatus::Eof,
    });
    let shown = transcript(&app);
    let closing = closing_text(a);
    for kept in [
        "prompt-1",
        "answer-1",
        closing.as_str(),
        "second",
        "partial",
    ] {
        assert_eq!(shown.matches(kept).count(), 1, "{kept}: {shown}");
    }
    // 再次重连：首个初始条目到达时才按新视图替换。
    app.begin_view();
    app.apply_view(LocalUpdate::Head(head(4, Some(b), true)));
    assert!(transcript(&app).contains("prompt-1"));
    app.apply_view(entry_update(user(3, b, 2, "second")));
    let shown = transcript(&app);
    assert!(
        !shown.contains("prompt-1") && !shown.contains("partial"),
        "{shown}"
    );
    app.apply_view(entry_update(step(4, b, 0).sent().entry()));
    assert_eq!(transcript(&app).matches("second").count(), 1);
}

#[test]
fn parked_message_reloaded_with_a_new_path_is_not_shown_twice() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    // 结局按 TurnId：暂驻时重连，新视图再给出同一轮的结局也不重复显示。
    let stopped = || step(2, t, 0).text("answer").stopped("failed").entry();
    app.apply_view(LocalUpdate::Head(head(2, Some(t), false)));
    app.apply_view(entry_update(stopped()));
    let closing = closing_text(t);
    assert!(docked(&app).contains(&closing), "{}", docked(&app));
    open_view(
        &mut app,
        head(2, Some(t), false),
        vec![user(1, t, 1, "prompt"), stopped()],
    );
    assert!(docked(&app).contains(&closing));
    assert!(!transcript(&app).contains(&closing), "{}", transcript(&app));
    app.apply_action(KeyAction::Clear);
    assert_eq!(transcript(&app).matches(&closing).count(), 1);
}

#[test]
fn ownerless_head_ends_the_turn_and_warns_once_per_view() {
    let mut app = test_app(true);
    let t = turn(1);
    let entries = || {
        vec![
            user(1, t, 1, "prompt"),
            step(2, t, 0)
                .text("calling")
                .tool(1, false)
                .completed_attempt(1)
                .executing()
                .entry(),
        ]
    };
    open_view(&mut app, head(2, Some(t), true), entries());
    assert_eq!(tool_states(&app), [ToolState::Running]);
    assert_eq!(app.phase, TurnPhase::Streaming);
    // 会话头之后紧接着给出当前位置的条目；收到它之前不拿新会话头配旧条目判定。
    app.apply_view(LocalUpdate::Head(head(2, Some(t), false)));
    assert_eq!(app.phase, TurnPhase::Streaming);
    assert!(app.dock.message().is_none(), "{}", docked(&app));
    app.apply_view(entry_update(entries().pop().unwrap()));
    assert_eq!(app.phase, TurnPhase::Idle);
    assert!(
        matches!(tool_states(&app)[..], [ToolState::Failed { .. }]),
        "结束后按会话库给出的结论显示：{:?}",
        tool_states(&app)
    );
    let warn = app.dock.message().unwrap().clone();
    assert_eq!(warn.level, NoticeLevel::Warn);
    assert!(warn.text.contains("执行者已经消失"), "{}", warn.text);
    // 结局先作为新消息暂驻，随后被 Warn 顶替，落回所属条目。
    assert_eq!(transcript(&app).matches(&closing_text(t)).count(), 1);
    app.apply_view(LocalUpdate::Head(head(2, Some(t), false)));
    app.apply_view(entry_update(entries().pop().unwrap()));
    app.apply_action(KeyAction::Clear);
    assert_eq!(transcript(&app).matches("执行者已经消失").count(), 1);
    open_view(&mut app, head(2, Some(t), false), entries());
    assert!(
        docked(&app).contains("执行者已经消失"),
        "新视图开始时再提示一次"
    );
    assert_eq!(transcript(&app).matches(&closing_text(t)).count(), 1);

    // 没有 Owner 的会话头先于关闭这一步的条目逐条到达：等到当前位置的条目再判定，不误报。
    let mut app = test_app(true);
    open_view(&mut app, head(2, Some(t), true), entries());
    app.apply_view(LocalUpdate::Head(head(2, Some(t), false)));
    app.apply_view(entry_update(step(2, t, 0).text("done").finished().entry()));
    assert_eq!(app.phase, TurnPhase::Idle);
    assert!(!docked(&app).contains("执行者已经消失"), "{}", docked(&app));
    assert!(!transcript(&app).contains("执行者已经消失"));
    assert!(!transcript(&app).contains(&closing_text(t)));
}

#[test]
fn pending_head_does_not_end_turns_by_the_superseded_head() {
    let mut app = test_app(true);
    let (a, b) = (turn(1), turn(2));
    // 上一轮停在未关闭的一步、没有 Owner：按会话头判为结束。
    open_view(
        &mut app,
        head(2, Some(a), false),
        vec![user(1, a, 1, "first"), step(2, a, 0).sent().entry()],
    );
    assert!(app.turn_ended(a));
    // 新一轮的会话头已到、条目尚未全部确认时退出：已确认的会话头仍指向上一轮，
    // 不据它把这一轮判为结束，未关闭的 summary 不作结局输出。
    app.apply_view(LocalUpdate::Head(head(5, Some(b), true)));
    app.apply_view(entry_update(user(3, b, 2, "second")));
    let running = step(4, b, 0).sent().entry();
    let ConversationEntry::Step { summary, .. } = running.clone() else {
        unreachable!()
    };
    app.apply_view(entry_update(running));
    let report = DetachReport {
        session_id: sid(),
        turn_id: Some(b),
        submission: None,
        submission_diagnostic: None,
        cancel: None,
        cancel_error: None,
        head: Some(head(5, Some(b), true)),
        summary,
    };
    let lines = detach_lines(report, app.exit_viewed(Some(b))).join("\n");
    assert!(!lines.contains(&format!("Turn {b}")), "{lines}");
    assert!(app.turn_ended(a), "已结束的一轮在会话头待确认时不反复");
    // 当前位置的条目到达后按新会话头判定。
    app.apply_view(entry_update(step(5, b, 1).sent().entry()));
    assert!(!app.turn_ended(b));
    assert!(app.turn_ended(a));
}

#[test]
fn head_diagnostic_is_one_error() {
    let mut app = test_app(true);
    let diagnosed = SessionHead {
        diagnostic: Some(local_error(
            LocalErrorKind::StoreUnavailable,
            "commit failed",
        )),
        ..head(0, None, false)
    };
    open_view(&mut app, diagnosed.clone(), Vec::new());
    app.apply_view(LocalUpdate::Head(diagnosed));
    let error = app.dock.message().unwrap();
    assert_eq!(error.level, NoticeLevel::Error);
    assert!(error.text.contains("commit failed"));
    app.apply_action(KeyAction::Clear);
    assert_eq!(transcript(&app).matches("commit failed").count(), 1);
}

#[test]
fn lost_observation_marks_running_tools_unknown_and_keeps_the_turn_running() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![
            user(1, t, 1, "prompt"),
            step(2, t, 0)
                .act(&[("read", SubcallStage::Dispatched)])
                .completed_attempt(1)
                .executing()
                .entry(),
        ],
    );
    let shown = transcript(&app);
    assert!(shown.contains("  dev.fs.read {} · 运行中"));
    assert!(!shown.contains("外部效果"));
    app.apply_view(LocalUpdate::Connection {
        status: ConnectionStatus::Idle,
    });
    assert_eq!(app.phase, TurnPhase::Streaming);
    assert!(!app.connected);
    assert_eq!(tool_states(&app), [ToolState::Unknown]);
    let shown = transcript(&app);
    assert!(shown.contains("  dev.fs.read {} · 观察结果未知"));
    assert!(!shown.contains("外部效果"));
    let warn = app.dock.message().unwrap();
    assert_eq!(
        (warn.level.clone(), warn.closing.clone()),
        (NoticeLevel::Warn, None)
    );
}

#[test]
fn own_messages_carry_their_level() {
    use CancelStatus::*;
    type Apply = Box<dyn Fn(&mut App, TurnId)>;
    let cases: Vec<(&str, Apply, NoticeLevel, &str)> = vec![
        (
            "rejected",
            Box::new(|app, id| {
                app.apply_submission(receipt(
                    id,
                    SubmissionResult::Rejected {
                        error: local_error(LocalErrorKind::BadRequest, "bad profile"),
                    },
                ))
            }),
            NoticeLevel::Error,
            "bad profile",
        ),
        (
            "not accepted",
            // 按 TurnId 查询确认后台没有这个请求。
            Box::new(|app, id| {
                app.apply_submission(LocalUpdate::Submit {
                    update: SubmissionUpdate::Receipt(SubmissionReceipt {
                        turn_id: id,
                        result: SubmissionResult::NotAccepted,
                        recovered: true,
                    }),
                })
            }),
            NoticeLevel::Error,
            "未被接受",
        ),
        (
            "unknown",
            Box::new(|app, id| {
                app.apply_submission(receipt(
                    id,
                    SubmissionResult::Unknown {
                        error: Some(local_error(LocalErrorKind::Transport, "socket closed")),
                    },
                ))
            }),
            NoticeLevel::Warn,
            "socket closed",
        ),
        (
            "recovered",
            Box::new(|app, id| {
                app.apply_submission(LocalUpdate::Submit {
                    update: SubmissionUpdate::Receipt(SubmissionReceipt {
                        turn_id: id,
                        result: accepted(id),
                        recovered: true,
                    }),
                })
            }),
            NoticeLevel::Info,
            "按 TurnId 查到已接受的请求",
        ),
        (
            "cancelled before sending",
            Box::new(|app, id| {
                app.apply_submission(LocalUpdate::Submit {
                    update: SubmissionUpdate::Receipt(SubmissionReceipt {
                        turn_id: id,
                        result: SubmissionResult::NotAccepted,
                        recovered: false,
                    }),
                })
            }),
            NoticeLevel::Info,
            "提交在发出前取消",
        ),
        (
            "cancel taken",
            Box::new(|app, id| app.apply_cancel_result(id, Ok(true))),
            NoticeLevel::Info,
            "后台已接管取消",
        ),
        (
            "cancel not taken",
            Box::new(|app, id| app.apply_cancel_result(id, Ok(false))),
            NoticeLevel::Warn,
            "后台未接管本次取消",
        ),
        (
            "cancel error",
            Box::new(|app, id| {
                app.apply_cancel_result(
                    id,
                    Err(local_error(LocalErrorKind::Internal, "cancel denied")),
                )
            }),
            NoticeLevel::Error,
            "cancel denied",
        ),
        (
            "own cancel unknown",
            Box::new(|app, id| {
                app.apply_submission(LocalUpdate::Cancel {
                    turn_id: id,
                    status: Unknown,
                    owned: None,
                    error: None,
                })
            }),
            NoticeLevel::Warn,
            "取消确认未知",
        ),
    ];
    for (name, apply, level, marker) in cases {
        let mut app = test_app(false);
        app.input.set_text("prompt");
        app.submit().unwrap();
        let (id, _) = app.submission_identity().unwrap();
        apply(&mut app, id);
        let pushed = app
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Status(status) => Some(status.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(pushed.len(), 1, "{name}: 一件事一条消息 {pushed:?}");
        assert_eq!(pushed[0].level, level, "{name}");
        assert!(
            pushed[0].text.contains(marker),
            "{name}: {}",
            pushed[0].text
        );
        assert_eq!(
            app.dock.message().is_some(),
            level != NoticeLevel::Info,
            "{name}"
        );
        if ["rejected", "not accepted", "cancelled before sending"].contains(&name) {
            assert_eq!(app.input.text(), "prompt", "{name}: 未被接受的输入归还");
        }
    }
}

#[test]
fn detach_lines_describe_receipts_cancel_and_outcome_in_words() {
    let id = turn(9);
    let report = |submission, summary: Option<lattice_local::TurnSummary>, owner| DetachReport {
        session_id: sid(),
        turn_id: Some(id),
        submission,
        submission_diagnostic: Some(local_error(LocalErrorKind::Transport, "late failure")),
        cancel: Some(CancelStatus::Unknown),
        cancel_error: Some(local_error(LocalErrorKind::Internal, "cancel denied")),
        head: Some(head(2, Some(id), owner)),
        summary,
    };
    let failed = match step(2, id, 0).stopped("failed").entry() {
        ConversationEntry::Step { summary, .. } => summary,
        ConversationEntry::Input { .. } | ConversationEntry::ContextOp { .. } => unreachable!(),
    };
    let lines = detach_lines(
        report(
            Some(SubmissionReceipt {
                turn_id: id,
                result: SubmissionResult::Unknown { error: None },
                recovered: false,
            }),
            failed.clone(),
            true,
        ),
        Viewed::Unknown,
    );
    let text = lines.join("\n");
    for marker in [
        "提交结果未知",
        "late failure",
        "取消未确认",
        "cancel denied",
        "失败：provider failure",
    ] {
        assert!(text.contains(marker), "{marker}: {text}");
    }
    assert!(lines.iter().all(|line| !line.contains("Some(")), "{text}");
    // 已显示的结局不重述；未关闭且仍有 Owner 时 summary 不是结局。
    assert!(
        !detach_lines(report(None, failed, true), Viewed::ClosingShown)
            .join("\n")
            .contains("失败")
    );
    // 退出报告中的未被接受同样按来源区分：不来自查询的是发出前取消。
    let not_accepted = |recovered| {
        detach_lines(
            DetachReport {
                submission: Some(SubmissionReceipt {
                    turn_id: id,
                    result: SubmissionResult::NotAccepted,
                    recovered,
                }),
                submission_diagnostic: None,
                cancel: None,
                cancel_error: None,
                ..report(None, None, true)
            },
            Viewed::Unknown,
        )
        .join("\n")
    };
    let cancelled = not_accepted(false);
    assert!(cancelled.contains("提交在发出前取消"), "{cancelled}");
    assert!(!cancelled.contains("查询"), "{cancelled}");
    let queried = not_accepted(true);
    assert!(
        queried.contains("按 TurnId 查询确认后台没有这个请求"),
        "{queried}"
    );
    let running = match step(2, id, 0).entry() {
        ConversationEntry::Step { summary, .. } => summary,
        ConversationEntry::Input { .. } | ConversationEntry::ContextOp { .. } => unreachable!(),
    };
    assert!(
        !detach_lines(report(None, running.clone(), true), Viewed::Unknown)
            .join("\n")
            .contains(&format!("Turn {id}"))
    );
    // 会话头在别的轮：app 按已确认的会话头与条目判定这一轮已不在执行时照常给出结局；
    // 只凭报告中的会话头不算，它可能早于这一轮被接受。
    let elsewhere = || DetachReport {
        head: Some(head(4, Some(turn(10)), true)),
        ..report(None, running.clone(), true)
    };
    let outcome = format!("Turn {id} 失败");
    assert!(
        detach_lines(elsewhere(), Viewed::Ended)
            .join("\n")
            .contains(&outcome)
    );
    assert!(
        !detach_lines(elsewhere(), Viewed::Unknown)
            .join("\n")
            .contains(&outcome)
    );
    // 收到无 Owner 的会话头、同一次推送里的最终条目未到就退出：报告中的 summary 仍是
    // 未关闭时的投影，不是结局，只有 app 确认结束才给出。
    let headless = || report(None, running.clone(), false);
    assert!(
        !detach_lines(headless(), Viewed::Unknown)
            .join("\n")
            .contains(&outcome)
    );
    assert!(
        detach_lines(headless(), Viewed::Ended)
            .join("\n")
            .contains(&outcome)
    );
}

#[test]
fn current_model_comes_from_head_after_rewind_and_root() {
    let mut app = test_app(true);
    let mut current = head(2, Some(turn(1)), false);
    current.agent = "latest-copy-agent".into();
    current.model = Some(ModelId::parse("latest-copy-model").unwrap());
    current.provider = Some(ProviderId::parse("latest-provider").unwrap());
    current.effort = Some(lattice_local::Effort::Low);
    open_view(&mut app, current.clone(), turns(1..=1));
    assert_eq!(
        app.current_target()
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("latest-provider/latest-copy-model")
    );
    assert_eq!(app.current_effort(), Some(lattice_local::Effort::Low));
    assert_eq!(app.current_agent(), "latest-copy-agent");
    current.position = NodeId(0);
    current.turn_id = None;
    current.path_replaced = true;
    app.apply_view(LocalUpdate::Head(current));
    assert_eq!(
        app.current_target()
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("latest-provider/latest-copy-model")
    );
    assert_eq!(app.current_effort(), Some(lattice_local::Effort::Low));
    app.apply_submission(receipt(turn(1), accepted(turn(1))));
    assert_eq!(
        app.current_agent(),
        "latest-copy-agent",
        "迟到回执不覆盖会话头的当前身份"
    );
}

#[test]
fn closed_reopened_and_retargeted_panels_ignore_late_success_and_failure() {
    use lattice_local::{Effort::Low, ModelCandidateQuery, ModelCandidates, ModelRef};
    let mut app = test_app(false);
    app.apply_builtin("/model");
    let closed = app.model_query.take().unwrap();
    assert_eq!(
        closed.query,
        ModelCandidateQuery::List {
            provider: None,
            ready_only: true
        }
    );
    app.apply_action(KeyAction::Clear);
    app.apply_models(
        closed.clone(),
        Ok(ModelCandidates {
            models: vec![model_candidate("p", "stale", &[])],
            warnings: vec![],
        }),
    );
    assert!(app.dock.shows_input(), "迟到成功不能重开面板");
    app.apply_builtin("/model");
    let current = app.model_query.take().unwrap();
    assert_eq!(
        current.query,
        ModelCandidateQuery::List {
            provider: None,
            ready_only: true
        }
    );
    app.apply_models(
        current,
        Ok(ModelCandidates {
            models: vec![model_candidate("p", "fresh", &[Low])],
            warnings: vec![],
        }),
    );
    app.apply_models(
        closed.clone(),
        Ok(ModelCandidates {
            models: vec![model_candidate("p", "stale", &[])],
            warnings: vec![],
        }),
    );
    app.apply_models(
        closed,
        Err(local_error(LocalErrorKind::Transport, "stale failure")),
    );
    assert!(app.dock.message_id().is_none(), "迟到失败不能发 Warn");
    app.apply_action(KeyAction::Submit);
    let pending = app
        .configure_request
        .take()
        .expect("选定新候选应发出 configure 请求");
    assert_eq!(
        pending.model,
        Some(ModelRef::parse("p/fresh").unwrap()),
        "旧响应不能取代新候选"
    );
    let mut configured = head(0, None, false);
    configured.provider = Some(ProviderId::parse("p").unwrap());
    configured.model = Some(ModelId::parse("fresh").unwrap());
    app.apply_configure(
        pending.generation,
        Ok(ConfigureReply {
            head: configured,
            adjustment: None,
        }),
    );
    app.apply_builtin("/effort");
    let old_effort = app.model_query.take().unwrap();
    assert_eq!(
        old_effort.query,
        ModelCandidateQuery::Target(ModelRef::parse("p/fresh").unwrap())
    );
    app.apply_action(KeyAction::Clear);
    // 已有会话当前模型不在普通列表也可以精确查询。
    let mut current = head(0, None, false);
    current.model = Some(ModelId::parse("deprecated").unwrap());
    app.apply_view(LocalUpdate::Head(current));
    app.apply_builtin("/effort");
    let current = app.model_query.take().unwrap();
    assert_eq!(
        current.query,
        ModelCandidateQuery::Target(ModelRef::parse("openai/deprecated").unwrap())
    );
    let mut changed = head(0, None, false);
    changed.provider = Some(ProviderId::parse("other").unwrap());
    changed.model = Some(ModelId::parse("unknown/model").unwrap());
    app.apply_view(LocalUpdate::Head(changed));
    let changed = app.model_query.take().unwrap();
    assert_eq!(
        changed.query,
        ModelCandidateQuery::Target(ModelRef::parse("other/unknown/model").unwrap())
    );
    app.apply_models(
        current,
        Err(local_error(
            LocalErrorKind::Transport,
            "wrong model failure",
        )),
    );
    app.apply_models(
        old_effort,
        Ok(ModelCandidates {
            models: vec![model_candidate("p", "fresh", &[Low])],
            warnings: vec![],
        }),
    );
    assert!(app.dock.message_id().is_none());
    app.apply_models(
        changed,
        Ok(ModelCandidates {
            models: vec![model_candidate("other", "unknown/model", &[])],
            warnings: vec![],
        }),
    );
    assert!(app.apply_action(KeyAction::Submit).is_none());
    assert!(!app.dock.shows_input(), "无可选档位的说明不能被选定");
    app.apply_action(KeyAction::Clear);
    app.apply_builtin("/model");
    let failed = app.model_query.take().unwrap();
    app.apply_models(
        failed,
        Err(local_error(LocalErrorKind::Transport, "current failure")),
    );
    assert!(docked(&app).contains("current failure"));
    app.apply_action(KeyAction::Clear);
    assert!(app.dock.shows_input());
}

#[test]
fn failed_tool_renders_tool_error_message() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), false),
        vec![
            user(1, t, 1, "check file"),
            step(2, t, 0)
                .failed_tool(1, "permission_denied", "工作区路径被策略拒绝")
                .finished()
                .entry(),
        ],
    );
    assert_eq!(
        tool_states(&app),
        vec![ToolState::Failed {
            output_len: 0,
            error: Some("工作区路径被策略拒绝".into()),
        }],
        "工具失败块应保存 ToolError.message"
    );
    let text = transcript(&app);
    assert!(
        text.contains("工作区路径被策略拒绝"),
        "对话记录应展开显示 ToolError.message：{text}"
    );
}

#[test]
fn configure_adjustment_shows_info_and_busy_shows_warn() {
    use lattice_local::{
        Effort::{High, Low, Medium},
        ModelCandidates,
    };
    let mut startup = App::new(
        SessionContext {
            session_id: sid(),
            initial_head: head(0, None, false),
            initial_adjustment: Some(lattice_local::EffortAdjustment {
                from: Some(High),
                to: Some(Medium),
            }),
        },
        false,
        Path::new("/nonexistent-tui-test-history"),
        PathBuf::from("/nonexistent-tui-test-workspace"),
    );
    assert!(
        startup.dock.message().is_none(),
        "启动时的 adjustment 是 Info，不暂驻 Dock"
    );
    assert!(
        transcript(&startup).contains("由 high 改为 medium"),
        "启动时的 adjustment 应进入对话记录：{}",
        transcript(&startup)
    );

    let choose_model = |app: &mut App| -> u64 {
        app.apply_builtin("/model");
        let q = app.model_query.take().unwrap();
        app.apply_models(
            q,
            Ok(ModelCandidates {
                models: vec![model_candidate("p", "next", &[Low])],
                warnings: vec![],
            }),
        );
        app.apply_action(KeyAction::Submit);
        app.configure_request
            .take()
            .expect("选定模型应生成 configure 请求")
            .generation
    };

    let g1 = choose_model(&mut startup);
    let mut updated = head(0, None, false);
    updated.provider = Some(ProviderId::parse("p").unwrap());
    updated.model = Some(ModelId::parse("next").unwrap());
    updated.effort = Some(Low);
    startup.apply_configure(
        g1,
        Ok(ConfigureReply {
            head: updated,
            adjustment: Some(lattice_local::EffortAdjustment {
                from: Some(Medium),
                to: Some(Low),
            }),
        }),
    );
    assert!(
        startup.dock.message().is_none(),
        "configure 回复中的 adjustment 是 Info，不暂驻 Dock"
    );
    assert!(
        transcript(&startup).contains("由 medium 改为 low"),
        "adjustment 应写入 Info 状态行：{}",
        transcript(&startup)
    );

    let g2 = choose_model(&mut startup);
    startup.apply_configure(
        g2,
        Err(local_error(LocalErrorKind::Busy, "session is busy")),
    );
    let busy = startup.dock.message().expect("Busy 应作为 Warn 暂驻 Dock");
    assert_eq!(busy.level, NoticeLevel::Warn);
    assert!(
        busy.text.contains("执行中不能修改设置"),
        "Busy 应说明执行中不能修改设置：{}",
        busy.text
    );
    startup.dock.release();

    let g3 = choose_model(&mut startup);
    startup.apply_configure(
        g3,
        Err(local_error(
            LocalErrorKind::BadRequest,
            "unsupported effort",
        )),
    );
    let err = startup
        .dock
        .message()
        .expect("配置拒绝应作为 Error 暂驻 Dock");
    assert_eq!(err.level, NoticeLevel::Error);
    assert!(err.text.contains("unsupported effort"), "{}", err.text);
}

#[test]
fn settings_changed_rejection_restores_input_and_shows_error() {
    let settings_changed = || LocalError {
        conflict: Some(lattice_local::ConflictReason::SettingsChanged),
        ..local_error(
            LocalErrorKind::Conflict,
            "session settings changed before turn acceptance",
        )
    };

    let mut direct = test_app(true);
    open_view(&mut direct, head(0, None, false), Vec::new());
    direct.input.set_text("manual prompt");
    let direct_req = direct.submit().expect("空闲手动提交应返回请求");
    assert_eq!(direct_req.trigger_channel, Channel::parse("tui").unwrap());
    assert_eq!(direct_req.expected_position, Some(NodeId(0)));
    assert!(
        direct_req.inputs[0].parts
            == [UserInputPart::Text {
                text: "manual prompt".into()
            }]
    );
    assert_eq!(direct_req.session, sid());
    assert_eq!(
        direct_req.workspace,
        Path::new("/nonexistent-tui-test-workspace")
    );
    assert_eq!(direct_req.expected_settings, Some(settings_version(0x11)));
    let (manual_turn, _) = direct.submission_identity().unwrap();
    direct.apply_submission(receipt(
        manual_turn,
        SubmissionResult::Rejected {
            error: settings_changed(),
        },
    ));
    assert_eq!(direct.input.text(), "manual prompt", "提交被拒后保留输入");
    let msg = direct.dock.message().expect("SettingsChanged 应暂驻 Error");
    assert_eq!(msg.level, NoticeLevel::Error);
    assert!(
        msg.text.contains("会话设置已变更"),
        "应说明会话设置已变更：{}",
        msg.text
    );
}

#[test]
fn context_op_renders_channel_and_edits_and_titles_use_node_ids() {
    let mut app = test_app(true);
    app.term_width = 80;
    app.term_height = 12;
    // 路径前端存在未绑定轮次的 ContextOp（NodeId(4)）与第 3 轮（NodeId(5)/6），翻到顶部时应以最早条目 NodeId(4) 作为 before。
    let mut entries = vec![context_op(4, 1)];
    entries.extend(turns(3..=4));
    let mut h = head(8, Some(turn(4)), false);
    h.has_older = Some(true);
    open_view(&mut app, h, entries);
    let rendered = transcript(&app);
    assert!(
        rendered.contains("prompt-3") && rendered.contains("answer-4"),
        "ContextOp 不得阻断后续条目渲染：{rendered}"
    );
    assert!(
        rendered.contains("── CONTEXT · tui ") && rendered.contains("@4 ──"),
        "ContextOp 应渲染带来源通道与节点号的标题线：{rendered}"
    );
    assert!(
        rendered.contains("• 移出节点 @1"),
        "ContextOp 应渲染中文编辑摘要：{rendered}"
    );
    let mut req = None;
    for _ in 0..20 {
        app.apply_action(KeyAction::ScrollPageUp);
        if let Some(found) = app.older_request.take() {
            req = Some(found);
            break;
        }
    }
    let req = req.expect("翻到顶部时应请求更早历史");
    assert_eq!(
        req.before,
        NodeId(4),
        "存在前置 ContextOp 时，before 必须取已装入的最早条目节点"
    );

    // 独立 Input（尚未被任何 Step 0 认领）应渲染 USER 标题线并标注自身 @1。
    let mut standalone = test_app(true);
    open_view(
        &mut standalone,
        head(1, None, false),
        vec![user(1, turn(1), 1, "standalone input")],
    );
    let shown = transcript(&standalone);
    let user_header = shown
        .lines()
        .find(|line| line.contains("── USER "))
        .expect("独立 Input 应显示 USER 标题线");
    assert!(
        user_header.ends_with("@1 ──"),
        "独立 Input 标题线应以 @1 标注节点号：{user_header}"
    );
    assert!(shown.contains("standalone input"), "{shown}");

    // 提交后等待提示派生显示，待真实 Input 与 Step 0 到达后自动清除并展示 @1 与 @2。
    let mut late = test_app(true);
    open_view(&mut late, head(0, None, false), Vec::new());
    late.input.set_text("late claim");
    let submit_req = late.submit().unwrap();
    let t = submit_req.turn_id;
    assert!(transcript(&late).contains("正在提交请求…"));
    late.push_status(status(NoticeLevel::Info, "after late submit"));
    late.apply_view(LocalUpdate::Head(head(2, Some(t), true)));
    late.apply_view(entry_update(user(1, t, 5, "late claim")));
    late.apply_view(entry_update(step(2, t, 0).turn_ordinal(5).sent().entry()));
    let shown = transcript(&late);
    assert_eq!(
        shown.matches("late claim").count(),
        1,
        "Step 0 到达后不得重复渲染用户输入：{shown}"
    );
    assert!(!shown.contains("正在提交请求…") && !shown.contains("等待对话同步"));
    let header = shown
        .lines()
        .find(|line| line.contains("── USER "))
        .unwrap();
    assert!(header.ends_with("@1 ──"), "USER 标题线应标注 @1：{header}");
    let assistant = shown
        .lines()
        .find(|line| line.contains("── unused "))
        .unwrap();
    assert!(
        assistant.ends_with("@2 ──"),
        "助手标题线应标注 @2：{assistant}"
    );
}

#[test]
fn incompatible_backend_observation_loss_never_suggests_reconnect() {
    let status = crate::connection::observation_lost_status(&ConnectionStatus::Error(
        lattice_local::LocalError::new(
            lattice_local::LocalErrorKind::IncompatibleBackend,
            &format!(
                "运行中的后台版本较新且不兼容（{}）；请换用匹配的前端",
                lattice_local::format_incompatible_peer(
                    lattice_local::current_protocol_version() + 1,
                    Some(4242),
                )
            ),
        ),
    ));
    assert_eq!(status.level, NoticeLevel::Error);
    assert!(
        status.text.contains("版本较新且不兼容") && status.text.contains("对端进程号：4242"),
        "应保留版本不兼容与对端进程号诊断：{}",
        status.text
    );
    assert!(
        !status.text.contains("/reconnect"),
        "协议版本不兼容时不应提示 /reconnect 重连：{}",
        status.text
    );
}

/// statusline 的运行状态只按条目与生成中的文字判定；断连时替换为已离线。
#[test]
fn activity_follows_entries_and_generating_text() {
    let mut app = test_app(true);
    assert_eq!(app.activity(), Activity::Ready);
    let t = turn(1);
    let prompt = user(1, t, 1, "prompt");
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![prompt.clone(), step(2, t, 0).sent().entry()],
    );
    assert_eq!(app.activity(), Activity::Waiting);
    app.apply_view(text(2, 0, 0, &[("hel", false)]));
    assert_eq!(app.activity(), Activity::Generating);
    // 退避及新请求等待首字期间都显示重试中。
    app.apply_view(entry_update(step(2, t, 0).retried("warn", "slow").entry()));
    assert_eq!(app.activity(), Activity::Retrying);
    app.apply_view(entry_update(
        step(2, t, 0).retried("warn", "slow").sent().entry(),
    ));
    assert_eq!(app.activity(), Activity::Retrying);
    app.apply_view(entry_update(
        step(2, t, 0)
            .retried("warn", "slow")
            .completed_attempt(1)
            .executing()
            .tool(1, false)
            .entry(),
    ));
    assert_eq!(app.activity(), Activity::Calling);
    app.connection_lost(&ConnectionStatus::Eof);
    assert_eq!(app.activity(), Activity::Offline);
}

/// 秒数从本客户端观察到这一轮开始时起算，每秒变化一次；回到空闲后清空。
#[tokio::test(start_paused = true)]
async fn elapsed_seconds_tick_while_running() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![user(1, t, 1, "prompt"), step(2, t, 0).sent().entry()],
    );
    assert_eq!(app.elapsed_secs, Some(0));
    let start = tokio::time::Instant::now();
    assert!(!app.tick_elapsed(start + std::time::Duration::from_millis(900)));
    assert!(app.tick_elapsed(start + std::time::Duration::from_secs(3)));
    assert_eq!(app.elapsed_secs, Some(3));
    assert!(!app.tick_elapsed(start + std::time::Duration::from_millis(3500)));
    app.apply_view(entry_update(
        step(2, t, 0).sent().text("done").finished().entry(),
    ));
    assert_eq!(app.phase, TurnPhase::Idle);
    assert_eq!(app.elapsed_secs, None);
    assert!(!app.tick_elapsed(start + std::time::Duration::from_secs(9)));
}

/// 工具行在工具名后写截断的单行参数 JSON；成功行没有 `▸`，运行中写“运行中”。
#[test]
fn tool_lines_show_arguments_and_static_running() {
    let mut app = test_app(true);
    let t = turn(1);
    open_view(
        &mut app,
        head(2, Some(t), true),
        vec![
            user(1, t, 1, "prompt"),
            step(2, t, 0).sent().executing().tool(1, false).entry(),
        ],
    );
    let shown = transcript(&app);
    assert!(
        shown.contains(r#"observe__workspace {"path":"a.txt"} · 运行中"#),
        "{shown}"
    );
    app.apply_view(entry_update(
        step(2, t, 0).sent().executing().tool(1, true).entry(),
    ));
    let shown = transcript(&app);
    assert!(
        shown.contains(r#"✓ observe__workspace {"path":"a.txt"} · 4 B"#),
        "{shown}"
    );
    assert!(!shown.contains('▸'), "{shown}");
    let narrow = crate::view::transcript_lines(&app, 30)
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let line = narrow
        .iter()
        .find(|line| line.contains("observe__workspace"))
        .unwrap();
    assert_eq!(line, r#"✓ observe__workspace {"… · 4 B"#, "{narrow:#?}");
}

#[test]
fn ended_step_lists_subcalls_changes_and_incomplete_reasons_in_order() {
    use lattice_local::{SubcallChange, SubcallEffect, SubcallEffects, SubcallOutcome, ToolError};
    let mut app = test_app(true);
    let t = turn(1);
    let change = |action: &str, target: &str| SubcallChange {
        action: action.into(),
        target: target.into(),
        residue: "none".into(),
    };
    let entries = vec![SubcallEffect {
        handle: "fs".into(),
        kind: "file".into(),
        changes: vec![change("write", "a"), change("delete", "b")],
    }];
    let calls = [
        (
            "write",
            SubcallStage::Settled {
                outcome: SubcallOutcome::Succeeded {
                    content_bytes: Some(12),
                },
                effects: SubcallEffects::Complete { entries },
            },
        ),
        (
            "open",
            SubcallStage::Settled {
                outcome: SubcallOutcome::Failed {
                    error: Some(ToolError {
                        code: "io".into(),
                        message: "读取失败".into(),
                    }),
                },
                effects: SubcallEffects::Complete { entries: vec![] },
            },
        ),
        (
            "move",
            SubcallStage::Settled {
                outcome: SubcallOutcome::Succeeded {
                    content_bytes: Some(5),
                },
                effects: SubcallEffects::Truncated { entries: vec![] },
            },
        ),
        (
            "list",
            SubcallStage::Settled {
                outcome: SubcallOutcome::Succeeded {
                    content_bytes: None,
                },
                effects: SubcallEffects::Unavailable,
            },
        ),
        ("read", SubcallStage::Dispatched),
    ];
    open_view(
        &mut app,
        head(2, Some(t), false),
        vec![
            user(1, t, 1, "prompt"),
            step(2, t, 0)
                .completed_attempt(1)
                .executing()
                .act(&calls)
                .entry(),
        ],
    );
    let shown = transcript(&app);
    let rows = shown
        .lines()
        .skip_while(|row| !row.contains("dev.fs.write"))
        .take_while(|row| row.starts_with("  "))
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            "  ✓ dev.fs.write {} · 12 B",
            "    write a",
            "    delete b",
            "  ▾ ✗ dev.fs.open {}",
            "    读取失败",
            "  ✓ dev.fs.move {} · 5 B",
            "    外部效果已截断，未列出其余项",
            "  dev.fs.list {} · succeeded；结果材料不可用",
            "    外部效果不可用",
            "  ▾ ✗ dev.fs.read {}",
            "    indeterminate",
            "    外部效果未确认",
        ],
        "{shown}"
    );
}

#[test]
fn stopped_tool_has_one_line_without_disclosure_marker() {
    for (outcome, label) in [("cancelled", "已取消"), ("deadline", "已超时")] {
        let mut app = test_app(true);
        let t = turn(1);
        open_view(
            &mut app,
            head(2, Some(t), true),
            vec![
                user(1, t, 1, "prompt"),
                step(2, t, 0)
                    .sent()
                    .executing()
                    .stopped_tool(1, outcome)
                    .entry(),
            ],
        );
        let shown = transcript(&app);
        let rows = shown
            .lines()
            .filter(|line| line.contains("observe__workspace"))
            .map(str::trim)
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [format!(
                r#"observe__workspace {{"path":"a.txt"}} · {label}"#
            )]
        );
        assert!(!shown.contains('▾'));
    }
}

fn store_hint_cases() -> Vec<(Option<lattice_local::StoreDiagnostic>, Option<&'static str>)> {
    use lattice_local::StoreDiagnostic;
    let version = |found| StoreDiagnostic::UnsupportedVersion {
        path: "/tmp/lattice.redb".into(),
        table: "meta".into(),
        key: "store_format_version".into(),
        found,
        supported: 11,
    };
    vec![
        (
            Some(version(10)),
            Some("提示：会话库格式过旧，请执行 `lattice daemon restart`"),
        ),
        (
            Some(version(12)),
            Some("提示：会话库来自较新版本的 LATTICE，请安装最新版本的 LATTICE"),
        ),
        (None, None),
        (Some(version(11)), None),
        (
            Some(StoreDiagnostic::Corruption {
                table: "meta".into(),
                key: "store_kind".into(),
            }),
            None,
        ),
    ]
}

#[test]
fn backend_error_statuses_append_store_hint_after_complete_message() {
    let id = turn(9);
    for (store, hint) in store_hint_cases() {
        let mut error = local_error(LocalErrorKind::StoreUnavailable, "模拟会话库错误");
        error.store = store.map(Box::new);
        let mut transport = error.clone();
        transport.kind = LocalErrorKind::Transport;
        let mut incompatible = error.clone();
        incompatible.kind = LocalErrorKind::IncompatibleBackend;
        let mut settings = error.clone();
        settings.conflict = Some(lattice_local::ConflictReason::SettingsChanged);
        let mut position = error.clone();
        position.conflict = Some(lattice_local::ConflictReason::PositionChanged);
        let history = "；原输入未放回，可按 Ctrl+↑ 从输入历史找回";
        for (name, actual, level, expected) in [
            (
                "配置传输失败",
                configure_failed_status(&transport),
                NoticeLevel::Warn,
                "修改会话设置结果未知：模拟会话库错误".to_owned(),
            ),
            (
                "配置失败",
                configure_failed_status(&error),
                NoticeLevel::Error,
                "修改会话设置失败：模拟会话库错误".into(),
            ),
            (
                "提交拒绝",
                rejected_status(id, &error, KeptInput::History),
                NoticeLevel::Error,
                format!("请求 {id} 被拒绝或回执失败：模拟会话库错误{history}"),
            ),
            (
                "设置变更拒绝",
                rejected_status(id, &settings, KeptInput::History),
                NoticeLevel::Error,
                format!("请求 {id} 被拒绝：会话设置已变更，请确认当前设置后重试{history}"),
            ),
            (
                "位置变更拒绝",
                rejected_status(id, &position, KeptInput::History),
                NoticeLevel::Error,
                format!("请求 {id} 被拒绝：会话位置已变更，请确认当前历史后重试{history}"),
            ),
            (
                "历史查询",
                older_turns_unavailable_status(&error),
                NoticeLevel::Warn,
                "更早的轮读取失败；再次翻到顶部时重新读取：模拟会话库错误".into(),
            ),
            (
                "执行诊断",
                execution_diagnostic_status(&error),
                NoticeLevel::Error,
                "执行诊断：模拟会话库错误".into(),
            ),
            (
                "提交未知",
                submission_unknown_status(id, Some(&error)),
                NoticeLevel::Warn,
                format!("提交结果未知：{id}；继续观察同一请求，不自动重发\n模拟会话库错误"),
            ),
            (
                "取消诊断",
                cancellation_status(id, CancelStatus::Unknown, Some(&error)),
                NoticeLevel::Error,
                format!(
                    "取消确认未知；请按 TurnId 查询或再次明确取消：{id}\n取消诊断：模拟会话库错误"
                ),
            ),
            (
                "协议不兼容",
                observation_lost_status(&ConnectionStatus::Error(incompatible)),
                NoticeLevel::Error,
                "本地协议版本不兼容，请退出并重启匹配的前端：模拟会话库错误".into(),
            ),
            (
                "观察失败",
                observation_lost_status(&ConnectionStatus::Error(error.clone())),
                NoticeLevel::Warn,
                "观察连接出错；执行状态未知，/reconnect 重连：模拟会话库错误".into(),
            ),
        ] {
            assert_eq!(actual.level, level, "{name} 的等级应保持不变");
            let expected = match hint {
                Some(hint) => {
                    assert_eq!(
                        actual.text.lines().last(),
                        Some(hint),
                        "{name} 提示应单独放在最后一行"
                    );
                    format!("{expected}\n{hint}")
                }
                None => {
                    assert!(!actual.text.contains("提示："), "{name} 不应追加提示");
                    expected
                }
            };
            assert_eq!(actual.text, expected, "{name} 的完整文案不符");
        }
        let mut busy = error.clone();
        busy.kind = LocalErrorKind::Busy;
        let busy_status = configure_failed_status(&busy);
        assert_eq!(busy_status.level, NoticeLevel::Warn);
        assert_eq!(
            busy_status.text,
            "当前有一轮正在执行，这一轮执行中不能修改设置"
        );
        for actual in [
            paste_image_failed_status(&error),
            preflight_failed_status(&error),
        ] {
            assert!(
                !actual.text.contains("提示："),
                "本地错误不应追加会话库提示"
            );
            assert_eq!(actual.level, NoticeLevel::Error);
        }
    }
    for actual in [
        submission_unknown_status(id, None),
        cancellation_status(id, CancelStatus::Unknown, None),
    ] {
        assert!(
            !actual.text.contains("提示："),
            "无错误时不应追加会话库提示"
        );
        assert_eq!(actual.level, NoticeLevel::Warn);
    }
}

#[test]
fn detach_store_hints_follow_each_error_as_separate_lines() {
    let id = turn(9);
    let identity = format!("session {} turn {id}", sid());
    for (store, hint) in store_hint_cases() {
        for source in ["拒绝", "提交未知", "取消诊断", "提交诊断"] {
            let mut error = local_error(LocalErrorKind::StoreUnavailable, "模拟会话库错误");
            error.store = store.clone().map(Box::new);
            let mut report = DetachReport {
                session_id: sid(),
                turn_id: Some(id),
                submission: None,
                submission_diagnostic: None,
                cancel: None,
                cancel_error: None,
                head: None,
                summary: None,
            };
            let expected_error = match source {
                "拒绝" => {
                    report.submission = Some(SubmissionReceipt {
                        turn_id: id,
                        recovered: false,
                        result: SubmissionResult::Rejected { error },
                    });
                    format!("请求 {identity} 被拒绝或回执失败：模拟会话库错误")
                }
                "提交未知" => {
                    report.submission = Some(SubmissionReceipt {
                        turn_id: id,
                        recovered: false,
                        result: SubmissionResult::Unknown { error: Some(error) },
                    });
                    format!("提交结果未知：{identity}；请按原身份查询：模拟会话库错误")
                }
                "取消诊断" => {
                    report.cancel_error = Some(error);
                    format!("取消诊断：{identity}：模拟会话库错误")
                }
                "提交诊断" => {
                    report.submission_diagnostic = Some(error);
                    format!("提交结果未知：{identity}；模拟会话库错误；已知观察与完成结果保持")
                }
                _ => unreachable!(),
            };
            let lines = detach_lines(report, Viewed::Unknown);
            let mut expected = vec![expected_error];
            if let Some(hint) = hint {
                expected.push(hint.to_owned());
            }
            assert_eq!(lines, expected, "{source} 的提示应紧跟对应错误");
            assert!(
                lines.iter().all(|line| !line.contains('\n')),
                "每条提示应为独立元素"
            );
        }
    }
    let cases = store_hint_cases();
    let with_diagnostic = |index: usize| {
        let mut error = local_error(LocalErrorKind::StoreUnavailable, "模拟会话库错误");
        error.store = cases[index].0.clone().map(Box::new);
        error
    };
    let summary = match step(2, id, 0).stopped("failed").entry() {
        ConversationEntry::Step { summary, .. } => summary,
        _ => unreachable!(),
    };
    let lines = detach_lines(
        DetachReport {
            session_id: sid(),
            turn_id: Some(id),
            submission: Some(SubmissionReceipt {
                turn_id: id,
                recovered: false,
                result: SubmissionResult::Rejected {
                    error: with_diagnostic(0),
                },
            }),
            cancel: Some(CancelStatus::Taken),
            cancel_error: Some(with_diagnostic(1)),
            submission_diagnostic: Some(with_diagnostic(0)),
            head: None,
            summary,
        },
        Viewed::Ended,
    );
    assert_eq!(
        lines,
        vec![
            format!("请求 {identity} 被拒绝或回执失败：模拟会话库错误"),
            cases[0].1.unwrap().into(),
            format!("后台已接管取消；持久终态仍待确认：{identity}"),
            format!("取消诊断：{identity}：模拟会话库错误"),
            cases[1].1.unwrap().into(),
            format!("提交结果未知：{identity}；模拟会话库错误；已知观察与完成结果保持"),
            cases[0].1.unwrap().into(),
            format!("Turn {id} 失败：provider failure"),
        ],
        "复合交接报告应将每条提示紧贴各自错误，并保留取消和结局顺序"
    );
}
