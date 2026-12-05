// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0
use super::*;
use serde_json::json;
#[test]
fn json_updates_keep_submission_receipt_and_error_shapes() {
    let id = lattice_local::new_turn_id();
    let sid = lattice_local::new_session_id();
    let error: LocalError = serde_json::from_value(
        json!({"kind":"bad_request","message":"exact rejection","recovery":null,"store":null}),
    )
    .unwrap();
    let updates = vec![
        LocalUpdate::Submit {
            update: SubmissionUpdate::Sending {
                turn_id: id,
                session_id: sid,
            },
        },
        LocalUpdate::Configure {
            session_id: sid,
            result: ConfigureResult::Configured {
                head: ipc_tests::head(id, false),
                adjustment: None,
            },
        },
        LocalUpdate::Submit {
            update: SubmissionUpdate::Receipt(SubmissionReceipt {
                turn_id: id,
                result: SubmissionResult::Rejected {
                    error: error.clone(),
                },
                recovered: false,
            }),
        },
        LocalUpdate::Cancel {
            turn_id: id,
            status: CancelStatus::Taken,
            owned: Some(true),
            error: None,
        },
        LocalUpdate::Head(ipc_tests::head(id, false)),
        LocalUpdate::Entry {
            entry: ipc_tests::entry(id, "completed"),
        },
        LocalUpdate::Text(TextUpdate {
            node: NodeId(2),
            attempt: 0,
            offset: 0,
            segments: vec![TextSegment::Text {
                text: "live".into(),
            }],
        }),
        LocalUpdate::Connection {
            status: ConnectionStatus::Eof,
        },
        LocalUpdate::Error { error },
    ];
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut state = RunRenderState::default();
    for update in &updates {
        render_update(update, &mut state, &mut out, &mut err, true, true).unwrap();
    }
    let records: Vec<serde_json::Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records,
        updates
            .iter()
            .map(|u| serde_json::to_value(u).unwrap())
            .collect::<Vec<_>>(),
        "每条更新原样交付，sending 后以 receipt 结束"
    );
    assert!(err.is_empty());
    assert_eq!(
        records
            .iter()
            .map(|r| r["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "submit",
            "configure",
            "submit",
            "cancel",
            "head",
            "entry",
            "text",
            "connection",
            "error"
        ]
    );
}

#[test]
fn json_and_human_configure_updates_render_expected_shapes_and_adjustment_line() {
    let id = lattice_local::new_turn_id();
    let sid = lattice_local::new_session_id();
    let head = ipc_tests::head(id, false);
    let error: LocalError = serde_json::from_value(
        json!({"kind":"bad_request","message":"unsupported effort","recovery":null,"store":null}),
    )
    .unwrap();
    let updates = [
        LocalUpdate::Configure {
            session_id: sid,
            result: ConfigureResult::Configured {
                head: head.clone(),
                adjustment: Some(EffortAdjustment {
                    from: Some(lattice_local::Effort::High),
                    to: Some(lattice_local::Effort::Medium),
                }),
            },
        },
        LocalUpdate::Configure {
            session_id: sid,
            result: ConfigureResult::Configured {
                head: head.clone(),
                adjustment: None,
            },
        },
        LocalUpdate::Configure {
            session_id: sid,
            result: ConfigureResult::Rejected {
                error: error.clone(),
            },
        },
        LocalUpdate::Configure {
            session_id: sid,
            result: ConfigureResult::Unknown { error: None },
        },
    ];
    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let mut state = RunRenderState::default();
    for update in &updates {
        render_update(
            update,
            &mut state,
            &mut json_out,
            &mut json_err,
            false,
            true,
        )
        .unwrap();
    }
    assert!(json_err.is_empty());
    let records: Vec<serde_json::Value> = String::from_utf8(json_out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records[0]["type"], "configure");
    assert_eq!(records[0]["session_id"], sid.to_string());
    assert_eq!(records[0]["result"], "configured");
    assert_eq!(records[0]["head"], serde_json::to_value(&head).unwrap());
    assert_eq!(
        records[0]["adjustment"],
        json!({"from":"high","to":"medium"})
    );
    assert_eq!(records[1]["result"], "configured");
    assert!(records[1]["adjustment"].is_null());
    assert_eq!(records[2]["result"], "rejected");
    assert_eq!(records[2]["error"]["message"], "unsupported effort");
    assert_eq!(records[3]["result"], "unknown");
    assert!(records[3]["error"].is_null());

    // 人类模式下只有带 adjustment 的 configure 输出一行调整说明。
    let mut human_out = Vec::new();
    let mut human_err = Vec::new();
    let mut human_state = RunRenderState::default();
    for update in &updates[0..2] {
        render_update(
            update,
            &mut human_state,
            &mut human_out,
            &mut human_err,
            false,
            false,
        )
        .unwrap();
    }
    assert!(human_out.is_empty());
    let err_text = String::from_utf8(human_err).unwrap();
    assert_eq!(
        err_text.lines().count(),
        1,
        "只有带 adjustment 的 configure 记录在人类模式下输出一行说明：{err_text}"
    );
    assert!(
        err_text.contains("high") && err_text.contains("medium"),
        "调整说明应标明原档位与新档位：{err_text}"
    );
}

#[test]
fn human_rejected_receipt_keeps_legacy_store_paths() {
    let id = lattice_local::new_turn_id();
    let paths = [
        "/home/test/state/lattice/sessions.git",
        "/home/test/state/lattice/projects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/invocations.git",
    ];
    let error:LocalError=serde_json::from_value(json!({"kind":"store_unavailable","message":"session store unavailable","store":{"type":"legacy_stores","paths":paths}})).unwrap();
    let receipt = SubmissionReceipt {
        turn_id: id,
        result: SubmissionResult::Rejected { error },
        recovered: false,
    };
    let mut state = RunRenderState::default();
    let mut out = Vec::new();
    let mut err = Vec::new();
    render_update(
        &LocalUpdate::Submit {
            update: SubmissionUpdate::Receipt(receipt.clone()),
        },
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    let text = String::from_utf8(err).unwrap();
    for path in paths {
        assert!(
            text.contains(path),
            "人类拒绝回执必须保留旧库路径 {path}：{text}"
        );
    }
    assert!(text.contains("session store unavailable"));
    assert!(text.contains(&id.to_string()));
    assert!(out.is_empty());
    assert_eq!(
        receipt_exit(&receipt.result),
        std::process::ExitCode::from(1)
    );
}
#[test]
fn human_entries_replace_streamed_text_and_print_one_final_summary() {
    let id = lattice_local::new_turn_id();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut state = RunRenderState::default();
    let updates = [
        LocalUpdate::Head(ipc_tests::head(id, true)),
        LocalUpdate::Text(TextUpdate {
            node: NodeId(2),
            attempt: 0,
            offset: 0,
            segments: vec![
                TextSegment::Text { text: "ans".into() },
                TextSegment::Reasoning {
                    text: "think".into(),
                },
            ],
        }),
        LocalUpdate::Entry {
            entry: ipc_tests::entry(id, "completed"),
        },
        LocalUpdate::Entry {
            entry: ipc_tests::entry(id, "completed"),
        },
    ];
    for update in &updates {
        render_update(update, &mut state, &mut out, &mut err, true, false).unwrap();
    }
    finish_human(&state, &mut out, &mut err, true).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "answer\n",
        "最终条目只补流式正文的剩余部分"
    );
    let err = String::from_utf8(err).unwrap();
    assert_eq!(err.lines().filter(|l| *l == "completed").count(), 1);
    assert!(err.contains("reasoning: think"));
    assert_eq!(
        summary_exit(state.summary.as_ref()),
        std::process::ExitCode::SUCCESS
    );
}
#[test]
fn human_finish_outcomes_render_completed_warn_and_failed_error_with_expected_exit_codes() {
    for (outcome, level, body, notice, expected_line, code) in [
        (
            "completed",
            "warn",
            "半截回答",
            "模型达到输出上限，回复已截断",
            "completed warn: 模型达到输出上限，回复已截断\n",
            0,
        ),
        (
            "failed",
            "error",
            "",
            "模型未返回任何内容",
            "failed error: 模型未返回任何内容\n",
            1,
        ),
        (
            "failed",
            "error",
            "过滤前半截正文",
            "模型回复已被内容过滤拦截",
            "failed error: 模型回复已被内容过滤拦截\n",
            1,
        ),
    ] {
        let id = lattice_local::new_turn_id();
        let mut entry = ipc_tests::entry(id, "completed");
        if let ConversationEntry::Step { reply, summary, .. } = entry.as_mut() {
            reply.as_mut().unwrap().assistant = lattice_session::test_helpers::assistant_msg(body);
            *summary = Some(
                serde_json::from_value(json!({
                    "outcome": outcome,
                    "notice": {"level": level, "text": notice},
                    "progress": {"progress": "closed", "end": {"end": "finish"}}
                }))
                .unwrap(),
            );
        }
        let mut state = RunRenderState::default();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        render_update(
            &LocalUpdate::Entry { entry },
            &mut state,
            &mut out,
            &mut err,
            false,
            false,
        )
        .unwrap();
        finish_human(&state, &mut out, &mut err, false).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            if body.is_empty() {
                String::new()
            } else {
                format!("{body}\n")
            }
        );
        assert_eq!(String::from_utf8(err).unwrap(), expected_line);
        assert_eq!(
            summary_exit(state.summary.as_ref()),
            std::process::ExitCode::from(code)
        );
    }
}

#[test]
fn durable_attempt_usage_is_reported_once_with_partial_totals() {
    let id = lattice_local::new_turn_id();
    let mut node = ipc_tests::entry(id, "completed");
    if let ConversationEntry::Step { step, .. } = node.as_mut() {
        let attempt = |n, usage| {
            serde_json::from_value(json!({"attempt":n,"origin":{"protocol":"chat-completions","provider_id":"openai"},"usage":usage,"usage_kind":"partial","cost":null,"progress":{"progress":"ended","end":{"end":"stopped","cause":{"cause":"process_exit"},"partial_text":null},"diagnostic":null},"end":{"end":"stopped","cause":{"cause":"process_exit"},"diagnostic":null,"partial_text":null},"retry_delay_ms":null})).unwrap()
        };
        step.attempts = vec![
            attempt(
                0,
                json!({"input":20,"output":10,"cache_read":null,"cache_write":null,"reasoning":null}),
            ),
            attempt(1, serde_json::Value::Null),
        ];
    }
    let mut state = RunRenderState::default();
    let mut out = Vec::new();
    let mut err = Vec::new();
    for _ in 0..2 {
        render_update(
            &LocalUpdate::Entry {
                entry: node.clone(),
            },
            &mut state,
            &mut out,
            &mut err,
            true,
            false,
        )
        .unwrap();
    }
    finish_human(&state, &mut out, &mut err, true).unwrap();
    let text = String::from_utf8(err).unwrap();
    let usage: serde_json::Value = serde_json::from_str(
        text.lines()
            .find_map(|line| line.strip_prefix("usage: "))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(usage["attempts"], 2, "重复 entry 不重复累计尝试");
    assert_eq!(usage["partial_attempts"], 2);
    assert_eq!(
        usage["input"],
        json!({"known":20,"complete":false,"overflowed":false})
    );
    assert_eq!(
        usage["output"],
        json!({"known":10,"complete":false,"overflowed":false})
    );
    assert_eq!(usage["cost"]["unknown_attempts"], 2);
}

#[test]
fn human_tool_results_wait_for_terminal_slots_or_execution_end() {
    let id = lattice_local::new_turn_id();
    let inv_id = "10000000-0000-4000-8000-000000000001";
    let mut node = ipc_tests::entry(id, "completed");
    let make_slot = |state: &str| -> SlotDetail {
        let (outcome, reason) = if state == "registered" {
            ("not_executed", serde_json::Value::Null)
        } else {
            (
                "indeterminate",
                json!({"kind": "indeterminate", "value": "no_result"}),
            )
        };
        serde_json::from_value(json!({
            "invocation_id": inv_id,
            "binding": {
                "session_id": ipc_tests::sid(),
                "turn_id": id,
                "model_step_ordinal": 0,
                "part_ordinal": 0,
                "method": "observe__workspace",
                "tool_identity": "test",
                "arguments_digest": "00".repeat(32)
            },
            "progress": {"state": state},
            "outcome": outcome,
            "reason": reason,
            "material": {"kind": "no_content"}
        }))
        .expect("构造 SlotDetail")
    };
    let make_result = |outcome: &str| -> StoredToolResult {
        let payload = if outcome == "indeterminate" {
            json!({"outcome": "indeterminate", "payload": "no_result"})
        } else {
            json!({"outcome": outcome})
        };
        serde_json::from_value(json!({
            "invocation_id": inv_id,
            "name": "observe__workspace",
            "payload": payload
        }))
        .expect("构造 StoredToolResult")
    };
    if let ConversationEntry::Step {
        step,
        reply,
        summary,
        ..
    } = node.as_mut()
    {
        step.progress = serde_json::from_value(json!({"progress":"executing"})).unwrap();
        *summary = None;
        step.slots.push(make_slot("registered"));
        reply
            .as_mut()
            .expect("测试条目应带回复")
            .results
            .push(make_result("not_executed"));
    }
    let mut state = RunRenderState::default();
    let mut out = Vec::new();
    let mut err = Vec::new();
    render_update(
        &LocalUpdate::Head(ipc_tests::head(id, true)),
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    render_update(
        &LocalUpdate::Entry {
            entry: node.clone(),
        },
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    assert!(
        !String::from_utf8_lossy(&err).contains("tool "),
        "运行中 Registered 不能提前打印 NotExecuted 并挡住最后结果"
    );
    if let ConversationEntry::Step { step, reply, .. } = node.as_mut() {
        step.slots[0] = make_slot("started");
        reply.as_mut().expect("测试条目应带回复").results[0] = make_result("indeterminate");
    }
    render_update(
        &LocalUpdate::Head(ipc_tests::head(id, false)),
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    for _ in 0..2 {
        render_update(
            &LocalUpdate::Entry {
                entry: node.clone(),
            },
            &mut state,
            &mut out,
            &mut err,
            false,
            false,
        )
        .unwrap();
    }
    let text = String::from_utf8(err).unwrap();
    assert_eq!(text.lines().filter(|l| l.starts_with("tool ")).count(), 1);
    assert!(text.contains("indeterminate"));
    assert!(!text.contains("not_executed"));
    for (slot_state, expected) in [("registered", "not_executed"), ("started", "indeterminate")] {
        let mut old = node.clone();
        if let ConversationEntry::Step { step, reply, .. } = old.as_mut() {
            step.slots[0] = make_slot(slot_state);
            reply.as_mut().expect("测试条目应带回复").results[0] = make_result(expected);
        }
        // 新观察者尚未显示旧轮的槽位；新一轮的 Owner 不能挡住旧轮的停止结果。
        let mut state = RunRenderState::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut new_head = ipc_tests::head(lattice_local::new_turn_id(), true);
        new_head.position = NodeId(4);
        render_update(
            &LocalUpdate::Head(new_head),
            &mut state,
            &mut out,
            &mut err,
            false,
            false,
        )
        .unwrap();
        for _ in 0..2 {
            render_update(
                &LocalUpdate::Entry { entry: old.clone() },
                &mut state,
                &mut out,
                &mut err,
                false,
                false,
            )
            .unwrap();
        }
        let text = String::from_utf8(err).unwrap();
        assert!(
            text.contains(expected),
            "新轮的 Owner 不能隐藏旧轮 {expected}：{text}"
        );
        assert_eq!(text.lines().filter(|l| l.starts_with("tool ")).count(), 1);
    }
}

#[test]
fn human_and_json_tool_failure_renders_tool_error_without_legacy_evidence() {
    let id = lattice_local::new_turn_id();
    let inv_id = "10000000-0000-4000-8000-000000000001";
    let mut node = ipc_tests::entry(id, "completed");
    if let ConversationEntry::Step { step, reply, .. } = node.as_mut() {
        reply.as_mut().expect("测试条目应带回复").results.push(
            serde_json::from_value(json!({
                "invocation_id": inv_id,
                "name": "observe__workspace",
                "payload": {
                    "outcome": "failed",
                    "payload": {
                        "code": "permission_denied",
                        "message": "路径被拒绝"
                    }
                }
            }))
            .expect("解析新结构终端结果"),
        );
        step.slots.push(
            serde_json::from_value(json!({
                "invocation_id": inv_id,
                "binding": {
                    "session_id": ipc_tests::sid(),
                    "turn_id": id,
                    "model_step_ordinal": 0,
                    "part_ordinal": 0,
                    "method": "observe__workspace",
                    "tool_identity": "fake-tool-v1",
                    "arguments_digest": "00".repeat(32)
                },
                "progress": {
                    "state": "terminal",
                    "outcome": "failed",
                    "reason": {"kind": "failed", "value": {"code": "permission_denied"}},
                    "material": {"kind": "no_content"}
                },
                "outcome": "failed",
                "reason": {"kind": "failed", "value": {"code": "permission_denied"}},
                "material": {"kind": "no_content"}
            }))
            .expect("解析新结构 SlotDetail"),
        );
    }

    let mut state = RunRenderState::default();
    let mut out = Vec::new();
    let mut err = Vec::new();
    render_update(
        &LocalUpdate::Head(ipc_tests::head(id, false)),
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    render_update(
        &LocalUpdate::Entry {
            entry: node.clone(),
        },
        &mut state,
        &mut out,
        &mut err,
        false,
        false,
    )
    .unwrap();
    let err_text = String::from_utf8(err).unwrap();
    assert!(
        err_text.contains(
            "tool observe__workspace {\"outcome\":\"failed\",\"payload\":{\"code\":\"permission_denied\",\"message\":\"路径被拒绝\"}}"
        ),
        "人类模式应输出 ToolError 载荷：{err_text}"
    );

    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let mut json_state = RunRenderState::default();
    render_update(
        &LocalUpdate::Entry { entry: node },
        &mut json_state,
        &mut json_out,
        &mut json_err,
        false,
        true,
    )
    .unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&json_out).expect("解析 entry JSONL 记录");
    assert!(record["step"]["slots"][0].get("evidence").is_none());
    assert_eq!(
        record["step"]["slots"][0]["binding"]["tool_identity"],
        "fake-tool-v1"
    );
}

#[test]
fn unsupported_store_versions_keep_json_and_add_human_guidance() {
    for (found, supported, hint) in [
        (
            10,
            11,
            "提示：会话库格式过旧，请执行 `lattice daemon restart`",
        ),
        (
            12,
            11,
            "提示：会话库来自较新版本的 LATTICE，请安装最新版本的 LATTICE",
        ),
    ] {
        let expected = json!({"type":"error", "kind":"store_unavailable", "message":"格式不符", "recovery":null,
            "store":{"type":"unsupported_version", "path":"/tmp/lattice.redb", "table":"meta", "key":"store_format_version", "found":found, "supported":supported}});
        let error: LocalError = serde_json::from_value(expected.clone()).unwrap();
        let (code, record) = error_record(&error.into());
        assert_eq!(code, 1);
        assert_eq!(record, expected, "JSON 错误形状与内容应保持不变");
        let mut human = Vec::new();
        render_human_error(&record, &mut human).unwrap();
        assert_eq!(
            String::from_utf8(human).unwrap(),
            format!("error: 格式不符\n{}\n{hint}\n", expected["store"])
        );
    }
}

fn partial_attempt(n: u32, partial: Option<&str>) -> AttemptDetail {
    serde_json::from_value(json!({
        "attempt":n,"origin":{"protocol":"chat-completions","provider_id":"openai"},
        "usage":null,"usage_kind":"partial","cost":null,
        "progress":{"progress":"ended","end":{"end":"stopped","cause":{"cause":"provider_error","retryable":true},"partial_text":partial},"diagnostic":"stream cut"},
        "end":{"end":"stopped","cause":{"cause":"provider_error","retryable":true},"diagnostic":"stream cut","partial_text":partial},"retry_delay_ms":null
    })).unwrap()
}

#[test]
fn stopped_partials_converge_for_fast_and_slow_observers_without_duplicates() {
    for completed in [false, true] {
        let id = lattice_local::new_turn_id();
        let mut first = ipc_tests::entry(id, "failed");
        if let ConversationEntry::Step { step, summary, .. } = first.as_mut() {
            step.attempts = vec![partial_attempt(0, Some("前缀后缀"))];
            step.progress = serde_json::from_value(json!({"progress":"requesting"})).unwrap();
            *summary = None;
        }
        let mut last = ipc_tests::entry(id, if completed { "completed" } else { "failed" });
        if let ConversationEntry::Step { step, .. } = last.as_mut() {
            let mut final_attempt = partial_attempt(1, None);
            final_attempt.progress = serde_json::from_value(json!({"progress":"ended","end":{"end":"completed","finish_reason":{"kind":"stop","raw":"stop"}},"diagnostic":null})).unwrap();
            final_attempt.end = serde_json::from_value(
                json!({"end":"completed","step":{"session_id":ipc_tests::sid(),"turn_id":id,"model_step_ordinal":0},"finish_reason":{"kind":"stop","raw":"stop"}}),
            )
            .unwrap();
            step.attempts = vec![
                partial_attempt(0, Some("前缀后缀")),
                if completed {
                    final_attempt
                } else {
                    partial_attempt(1, Some("第二段"))
                },
            ];
        }
        let mut outputs = Vec::new();
        for fast in [false, true] {
            let mut state = RunRenderState::default();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut updates = Vec::new();
            if fast {
                updates.push(LocalUpdate::Text(TextUpdate {
                    node: NodeId(2),
                    attempt: 0,
                    offset: 0,
                    segments: vec![TextSegment::Text {
                        text: "前缀".into(),
                    }],
                }));
                updates.push(LocalUpdate::Entry {
                    entry: first.clone(),
                });
                updates.push(LocalUpdate::Text(TextUpdate {
                    node: NodeId(2),
                    attempt: 1,
                    offset: 0,
                    segments: vec![TextSegment::Text {
                        text: if completed { "ans" } else { "第二" }.into(),
                    }],
                }));
            }
            updates.extend([
                LocalUpdate::Entry {
                    entry: last.clone(),
                },
                LocalUpdate::Entry {
                    entry: last.clone(),
                },
            ]);
            for update in updates {
                render_update(&update, &mut state, &mut out, &mut err, false, false).unwrap();
            }
            if state.newline {
                writeln!(out).unwrap();
            }
            outputs.push((
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            ));
        }
        assert_eq!(outputs[0], outputs[1], "快慢观察者必须逐字节一致");
        assert_eq!(
            outputs[0].0,
            if completed {
                "前缀后缀\n\nanswer\n"
            } else {
                "前缀后缀\n\n第二段\n"
            }
        );
        assert_eq!(
            outputs[0].1,
            if completed {
                "提示：第 1 次请求已中断，回复不完整\n"
            } else {
                "提示：第 1 次请求已中断，回复不完整\n提示：第 2 次请求已中断，回复不完整\n"
            }
        );
        for forbidden in [
            "。",
            "你",
            "您",
            "我们",
            "它",
            "该",
            "此",
            "AttemptEndDetail",
            "partial_text",
            "Stopped",
        ] {
            assert!(
                !outputs[0].1.contains(forbidden),
                "提示不得包含 {forbidden}"
            );
        }
    }
}
