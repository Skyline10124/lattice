// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn started(db: &SessionStore) -> SessionExecutionLock {
    let lock = db.try_lock_session(sid(1)).unwrap();
    accept_prepared(db, &lock, accept(sid(1), tid(1))).unwrap();
    db.start_request(&lock, key(tid(1), 0, 0), origin(), now())
        .unwrap();
    lock
}

fn partial(end: &AttemptEndDetail) -> Option<&str> {
    let AttemptEndDetail::Stopped { partial_text, .. } = end else {
        panic!("必须是停止尝试");
    };
    partial_text.as_deref()
}

#[test]
fn partial_text_write_bounds_outcomes_and_redacted_debug() {
    for cause in [
        StopCause::Cancelled,
        StopCause::ProviderError { retryable: false },
    ] {
        for length in [0, lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES] {
            let (_dir, layout, db) = store();
            let lock = started(&db);
            let before = records(&db);
            let mut stop = stopped(key(tid(1), 0, 0), cause.clone());
            stop.partial_text =
                Some("x".repeat(lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES + 1));
            assert!(
                matches!(
                    db.stop_attempt(&lock, stop.clone(), now()),
                    Err(StoreError::InvalidInput {
                        field: "partial_text",
                        ..
                    })
                ),
                "超限必须在写入前拒绝"
            );
            assert!(before == records(&db), "超限不得改变任何持久记录");
            stop.partial_text = Some("x".repeat(length));
            assert!(!format!("{stop:?}").contains("xxxxxxxx"));
            let end = AttemptEnd::Stopped {
                cause: cause.clone(),
                partial_text: stop.partial_text.clone(),
            };
            assert!(
                !format!("{end:?}").contains("xxxxxxxx"),
                "停止结论的 Debug 不得包含正文"
            );
            db.stop_attempt(&lock, stop, now()).unwrap();
            let turn = detail(&db);
            assert_eq!(
                partial(&turn.steps[0].attempts[0].end),
                (length > 0).then(|| "x".repeat(length)).as_deref()
            );
            assert_eq!(
                turn.steps[0].end,
                StepEnd::Stop {
                    cause: cause.clone()
                }
            );
            assert_eq!(
                turn.summary.outcome,
                if cause == StopCause::Cancelled {
                    PublicTurnOutcome::Cancelled
                } else {
                    PublicTurnOutcome::Failed
                }
            );
            assert!(!format!("{:?}", turn.steps[0].attempts[0]).contains("xxxxxxxx"));
            drop(lock);
            drop(db);
            assert_eq!(detail(&SessionStore::open(&layout).unwrap()), turn);
        }
    }
}

#[test]
fn partial_text_retries_and_all_read_summaries_stay_distinct() {
    for complete in [false, true] {
        let (_dir, layout, db) = store();
        let lock = started(&db);
        for (index, text) in [Some("第一段正文"), Some("第二段正文")]
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                db.start_request(&lock, key(tid(1), 0, index as u32), origin(), now())
                    .unwrap();
            }
            let mut stop = stopped(
                key(tid(1), 0, index as u32),
                StopCause::ProviderError { retryable: true },
            );
            stop.partial_text = text.map(str::to_owned);
            db.stop_attempt(&lock, stop, now()).unwrap();
        }
        db.start_request(&lock, key(tid(1), 0, 2), origin(), now())
            .unwrap();
        assert_eq!(
            detail(&db).steps[0].attempts[2].end,
            AttemptEndDetail::Stopped {
                cause: StopCause::ProcessExit,
                diagnostic: None,
                partial_text: None
            }
        );
        if complete {
            db.close_step(
                &lock,
                CloseStep::Finish(Box::new(reply(key(tid(1), 0, 2), 0))),
                now(),
            )
            .unwrap();
        } else {
            let mut stop = stopped(key(tid(1), 0, 2), StopCause::Cancelled);
            stop.partial_text = Some("取消前的正文".into());
            db.stop_attempt(&lock, stop, now()).unwrap();
        }
        let turn = detail(&db);
        assert_eq!(partial(&turn.steps[0].attempts[0].end), Some("第一段正文"));
        assert_eq!(partial(&turn.steps[0].attempts[1].end), Some("第二段正文"));
        let read = db.begin_read().unwrap();
        assert_eq!(
            read.log(sid(1))
                .unwrap()
                .nodes
                .iter()
                .find_map(|row| row.turn_start.as_ref())
                .unwrap()
                .summary,
            turn.summary
        );
        let projected = read.effective_context(sid(1), NodeId(2)).unwrap().project();
        let serialized = serde_json::to_string(&projected).unwrap();
        assert!(!serialized.contains("第一段正文"));
        assert!(!serialized.contains("第二段正文"));
        assert_eq!(serialized.contains("lattice-interrupted"), !complete);
        for entry in [
            read.entry(NodeRef {
                session_id: sid(1),
                node: NodeId(2),
            })
            .unwrap(),
            read.view(sid(1), 1).unwrap().entries.pop().unwrap(),
        ] {
            let ConversationEntry::Step {
                step,
                summary,
                reply,
                ..
            } = entry
            else {
                panic!("末端必须是步骤")
            };
            assert_eq!(step, turn.steps[0]);
            assert_eq!(summary, Some(turn.summary.clone()));
            assert_eq!(reply.is_some(), complete);
        }
        drop(read);
        accept_prepared(&db, &lock, accept(sid(1), tid(2))).unwrap();
        let (history, _) = db
            .begin_read()
            .unwrap()
            .history(sid(1), NodeId(3), 1)
            .unwrap();
        let ConversationEntry::Step { step, summary, .. } = history.last().unwrap() else {
            panic!("历史末端必须是步骤")
        };
        assert_eq!(step, &turn.steps[0]);
        assert_eq!(summary, &Some(turn.summary));
        drop(lock);
        drop(db);
        SessionStore::open(&layout).unwrap();
    }
}

#[test]
fn partial_text_log_and_sent_projection_skip_payload_without_buffering() {
    let (_dir, _layout, db) = store();
    let lock = started(&db);
    let mut stop = stopped(
        key(tid(1), 0, 0),
        StopCause::ProviderError { retryable: false },
    );
    stop.partial_text = Some("部分正文".into());
    db.stop_attempt(&lock, stop, now()).unwrap();
    let expected = db.begin_read().unwrap().log(sid(1)).unwrap();
    // 畸形正文必须被轻量投影直接跳过，完整读取仍拒绝。
    db.edit_test_node(
        NodeRef {
            session_id: sid(1),
            node: NodeId(2),
        },
        |wire| {
            wire["attempts"][0]["progress"]["end"]["partial_text"] =
                json!({"不应缓冲": [false, 17]});
        },
    )
    .unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(read.log(sid(1)).unwrap(), expected);
    assert!(
        !read
            .attempt_is_sent(sid(1), NodeId(2), key(tid(1), 0, 0))
            .unwrap()
    );
    assert!(matches!(
        read.entry(NodeRef {
            session_id: sid(1),
            node: NodeId(2)
        }),
        Err(StoreError::Corruption { .. })
    ));
}

#[test]
fn partial_text_open_and_local_validation_reject_malformed_attempts() {
    for case in [
        "missing",
        "empty",
        "oversize",
        "step_cause",
        "completed_without_reply",
        "sent_before_reply",
        "completed_before_reply",
    ] {
        let (_dir, layout, db) = store();
        let lock = started(&db);
        db.stop_attempt(
            &lock,
            stopped(
                key(tid(1), 0, 0),
                StopCause::ProviderError { retryable: true },
            ),
            now(),
        )
        .unwrap();
        if case.ends_with("before_reply") {
            db.start_request(&lock, key(tid(1), 0, 1), origin(), now())
                .unwrap();
            db.close_step(
                &lock,
                CloseStep::Finish(Box::new(reply(key(tid(1), 0, 1), 0))),
                now(),
            )
            .unwrap();
        }
        db.edit_test_node(
            NodeRef {
                session_id: sid(1),
                node: NodeId(2),
            },
            |wire| {
                let progress = &mut wire["attempts"][0]["progress"];
                match case {
                    "missing" => {
                        progress["end"]
                            .as_object_mut()
                            .unwrap()
                            .remove("partial_text");
                    }
                    "empty" => progress["end"]["partial_text"] = json!(""),
                    "oversize" => {
                        progress["end"]["partial_text"] =
                            json!("x".repeat(lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES + 1))
                    }
                    "step_cause" => {
                        progress["end"]["cause"] =
                            serde_json::to_value(StopCause::ModelStepLimit).unwrap()
                    }
                    "sent_before_reply" => *progress = json!({"progress": "sent"}),
                    _ => progress["end"] = json!({"end": "completed", "finish_reason": null}),
                }
            },
        )
        .unwrap();
        assert!(
            matches!(
                db.begin_read().unwrap().turn_detail(sid(1), tid(1)),
                Err(StoreError::Corruption { .. })
            ),
            "局部读取必须拒绝 {case}"
        );
        drop(lock);
        drop(db);
        assert!(
            matches!(
                SessionStore::open(&layout),
                Err(StoreError::Corruption { .. })
            ),
            "严格打开必须拒绝 {case}"
        );
    }
}

#[test]
fn partial_text_context_preserves_previous_stopped_attempt_before_sent() {
    let (_dir, _layout, db) = store();
    let lock = started(&db);
    let mut stop = stopped(
        key(tid(1), 0, 0),
        StopCause::ProviderError { retryable: true },
    );
    stop.partial_text = Some("断流正文".into());
    db.stop_attempt(&lock, stop, now()).unwrap();
    db.start_request(&lock, key(tid(1), 0, 1), origin(), now())
        .unwrap();
    let read = db.begin_read().unwrap();
    let context = read.effective_context(sid(1), NodeId(2)).unwrap();
    let wire = serde_json::to_string(&context.project()).unwrap();
    assert!(wire.contains("断流正文"));
    assert!(wire.contains("provider_error"));
    assert!(!wire.contains("process_exit"));
    let pending = ContextInput::new(
        channel("ipc"),
        vec![MessageSemantic::Text {
            text: "新输入".into(),
        }],
    );
    let pending = pending.unwrap();
    let with_pending = read
        .effective_context_with_pending(sid(1), NodeId(2), &[pending])
        .unwrap();
    assert!(
        serde_json::to_string(&with_pending.project())
            .unwrap()
            .contains("断流正文")
    );
    assert_eq!(
        read.inspect_context(sid(1), Some(NodeId(2))).unwrap().1,
        context.inspect()
    );
}

#[test]
fn partial_text_trigger_and_open_dfs_agree_when_input_is_omitted() {
    for mode in ["partial", "empty", "omitted"] {
        let (_dir, layout, db) = store();
        let lock = started(&db);
        let mut stop = stopped(key(tid(1), 0, 0), StopCause::Cancelled);
        stop.partial_text = (mode != "empty").then(|| "保留正文".into());
        db.stop_attempt(&lock, stop, now()).unwrap();
        let mut edits = vec![ContextEdit::omit_node(NodeId(1))];
        if mode == "omitted" {
            edits.push(ContextEdit::omit_node(NodeId(2)));
        }
        db.apply_context_op(
            &lock,
            ApplyContextOp::new(
                sid(1),
                project(1),
                ContextOp::new(channel("ipc"), edits).unwrap(),
                now(),
            ),
        )
        .unwrap();
        let input = TriggerTurn {
            session_id: sid(1),
            turn_id: tid(2),
            project_path: project(1),
            trigger_channel: channel("ipc"),
            config: config(),
            accepted_at: now(),
            settings_version: accept(sid(1), tid(2)).settings_version,
            expected_position: None,
        };
        if mode == "partial" {
            db.trigger_turn(&lock, input).unwrap();
        } else {
            assert!(matches!(
                db.trigger_turn(&lock, input.clone()),
                Err(StoreError::InvalidInput { .. })
            ));
            // 先用有效父链产生真实触发记录，再改回空父链，核对打开的 DFS 判定。
            db.rewind(&lock, NodeId(2), &project(1), now()).unwrap();
            db.trigger_turn(&lock, input).unwrap();
            db.edit_test_node(
                NodeRef {
                    session_id: sid(1),
                    node: NodeId(4),
                },
                |wire| wire["parent"] = json!(3),
            )
            .unwrap();
        }
        drop(lock);
        drop(db);
        let reopened = SessionStore::open(&layout);
        if mode == "partial" {
            reopened.unwrap();
        } else {
            assert!(matches!(reopened, Err(StoreError::Corruption { .. })));
        }
    }
}

#[test]
fn partial_text_log_rejects_mismatched_progress_and_end_tags() {
    for case in [
        "missing_end",
        "missing_diagnostic",
        "sent_with_end",
        "unknown_end",
        "stopped_with_finish_reason",
    ] {
        let (_dir, _layout, db) = store();
        let lock = started(&db);
        db.stop_attempt(
            &lock,
            stopped(key(tid(1), 0, 0), StopCause::Cancelled),
            now(),
        )
        .unwrap();
        db.edit_test_node(
            NodeRef {
                session_id: sid(1),
                node: NodeId(2),
            },
            |wire| {
                let progress = &mut wire["attempts"][0]["progress"];
                match case {
                    "missing_end" => {
                        progress.as_object_mut().unwrap().remove("end");
                    }
                    "missing_diagnostic" => {
                        progress.as_object_mut().unwrap().remove("diagnostic");
                    }
                    "sent_with_end" => progress["progress"] = json!("sent"),
                    "unknown_end" => progress["end"]["end"] = json!("unknown"),
                    _ => progress["end"]["finish_reason"] = Value::Null,
                }
            },
        )
        .unwrap();
        assert!(
            matches!(
                db.begin_read().unwrap().log(sid(1)),
                Err(StoreError::Corruption { .. })
            ),
            "轻量投影必须拒绝标签或字段错配：{case}"
        );
    }
}
