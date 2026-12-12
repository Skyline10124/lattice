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
fn partial_text_retries_and_all_read_summaries_stay_distinct() {
    for complete in [false, true] {
        let (_dir, layout, db) = store();
        let lock = started(&db);
        let mut oversize = stopped(key(tid(1), 0, 0), StopCause::Cancelled);
        oversize.partial_text =
            Some("x".repeat(lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES + 1));
        assert!(matches!(
            db.stop_attempt(&lock, oversize, now()),
            Err(StoreError::InvalidInput {
                field: "partial_text",
                ..
            })
        ));
        for (index, text) in [Some("第一段正文"), Some("")].into_iter().enumerate() {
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
        assert_eq!(partial(&turn.steps[0].attempts[1].end), None);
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
        assert_eq!(serialized.contains("取消前的正文"), !complete);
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
        if case == "empty" {
            let mut end = serde_json::to_value(&detail(&db).steps[0].attempts[0].end).unwrap();
            end["partial_text"] = json!("");
            assert!(serde_json::from_value::<AttemptEndDetail>(end).is_err());
        }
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

    // 轻量 `log()` 跳过 `partial_text` 载荷，但仍拒绝进度与结论标签错配。
    let (_dir, _layout, db) = store();
    let lock = started(&db);
    db.stop_attempt(
        &lock,
        stopped(key(tid(1), 0, 0), StopCause::Cancelled),
        now(),
    )
    .unwrap();
    let expected = db.begin_read().unwrap().log(sid(1)).unwrap();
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
    assert_eq!(db.begin_read().unwrap().log(sid(1)).unwrap(), expected);
    db.edit_test_node(
        NodeRef {
            session_id: sid(1),
            node: NodeId(2),
        },
        |wire| {
            wire["attempts"][0]["progress"]["end"]["finish_reason"] = Value::Null;
        },
    )
    .unwrap();
    assert!(matches!(
        db.begin_read().unwrap().log(sid(1)),
        Err(StoreError::Corruption { .. })
    ));
}
