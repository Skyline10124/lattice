use super::*;
use serde_json::json;

fn closed(end: Value) -> Value {
    json!({"progress":"closed","end":end})
}
fn finish() -> Value {
    closed(json!({"end":"finish"}))
}
fn stop(cause: &str) -> Value {
    closed(json!({"end":"stop","cause":{"cause":cause}}))
}
fn summary(outcome: &str, progress: &Value) -> Value {
    let notice = match outcome {
        "completed" => Value::Null,
        "failed" => json!({"level":"error","text":"进程退出"}),
        _ => json!({"level":"info","text":"用户取消"}),
    };
    json!({"outcome":outcome,"notice":notice,"progress":progress})
}
fn input_entry(node: u64) -> Value {
    json!({
        "type": "entry",
        "kind": "input",
        "node": node,
        "accepted_at": "2026-10-16T00:00:00Z",
        "input": {
            "channel": "cli",
            "message": {"role": "user", "parts": [{"semantic": {"text": {"text": "hi"}}, "replay_state": null}]}
        }
    })
}
fn context_op_entry(node: u64, target: u64) -> Value {
    json!({
        "type": "entry",
        "kind": "context_op",
        "node": node,
        "accepted_at": "2026-10-16T00:00:00Z",
        "op": {
            "channel": "cli",
            "edits": [{"kind": "omit_node", "node": target}]
        }
    })
}
/// 扁平 `Step` 条目；`summary` 为 `None` 时不带该字段，`ordinal == 0` 时顶层附带 `agent_name`。
fn step(node: u64, ordinal: u64, progress: Value, summary: Option<Value>, reply: &str) -> Value {
    let end = match &progress["end"] {
        Value::Null => json!({"end":"stop","cause":{"cause":"process_exit"}}),
        end => end.clone(),
    };
    let mut entry = json!({
        "type": "entry",
        "kind": "step",
        "node": node,
        "step": {
            "node": node,
            "key": {"turn_id": "t", "ordinal": ordinal},
            "progress": progress,
            "end": end,
            "attempts": [],
            "slots": [],
            "updated_at": "2026-10-16T00:00:01Z"
        },
        "retries": []
    });
    if ordinal == 0 {
        entry["agent_name"] = json!("reader");
    }
    if !reply.is_empty() {
        entry["reply"] = json!({
            "assistant": {
                "role": "assistant",
                "provider_origin": {"protocol": "chat-completions", "provider_id": "primary"},
                "parts": [{"semantic": {"text": {"text": reply}}, "replay_state": null}]
            },
            "results": []
        });
        entry["step"]["attempts"] = json!([{
            "attempt": 0,
            "origin": {"protocol": "chat-completions", "provider_id": "primary"},
            "usage": null,
            "usage_kind": "partial",
            "cost": null,
            "progress": {"progress": "ended", "end": {"end": "completed"}, "diagnostic": null},
            "end": {"end": "completed", "step": {"turn_id": "t", "model_step_ordinal": ordinal}},
            "retry_delay_ms": null
        }]);
    }
    if let Some(summary) = summary {
        entry["summary"] = summary;
    }
    entry
}
fn settings_version() -> String {
    "11".repeat(32)
}
fn head(owner: bool) -> Value {
    json!({"type":"head","session_id":"s","position":3,"agent":"reader","model":"m","provider":"p","effort":null,"settings_version":settings_version(),"turn_id":"t","owner":owner,
        "diagnostic":null,"path_replaced":false})
}
fn sending() -> Value {
    json!({"type":"submit","stage":"sending","turn_id":"t","session_id":"s"})
}
fn accepted() -> Value {
    json!({"type":"submit","stage":"receipt","turn_id":"t","result":"accepted","recovered":false,
        "turn":{"session_id":"s","turn_id":"t","start_node":2,"input_nodes":[1]}})
}
fn rejected(kind: &str, conflict: Option<&str>) -> Value {
    json!({"type":"submit","stage":"receipt","turn_id":"t","result":"rejected","recovered":false,
        "error":{"kind":kind,"message":"rejected","conflict":conflict}})
}
fn parse(values: &[Value]) -> SendOutcome {
    parse_send_stdout(
        values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
        Some(0),
    )
}

#[test]
fn nothing_to_cancel_requires_status_none_and_a_session() {
    let record = json!({"type":"cancel","session_id":"s","turn_id":null,"status":"none"});
    assert_eq!(
        parse_record(&record).unwrap(),
        SendRecord::Cancel(CancelRecord::NothingToCancel {
            session_id: "s".into()
        })
    );
    for invalid in [
        json!({"type":"cancel","session_id":"s","turn_id":null}),
        json!({"type":"cancel","session_id":"s","turn_id":null,"status":"taken"}),
        json!({"type":"cancel","turn_id":null,"status":"none"}),
        json!({"type":"cancel","session_id":"s","turn_id":"t","status":"none"}),
    ] {
        assert!(parse_record(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn not_accepted_before_request_write_is_a_valid_receipt() {
    let parsed = parse(&[
        sending(),
        json!({"type":"submit","stage":"receipt","turn_id":"t","result":"not_accepted","recovered":false}),
    ]);
    assert!(
        parsed.malformed_lines.is_empty(),
        "{:?}",
        parsed.malformed_lines
    );
    assert!(matches!(
        parsed.receipt(),
        Some(Receipt {
            result: ReceiptResult::NotAccepted,
            recovered: false,
            ..
        })
    ));
    assert_eq!(derive_send_exit_code(&parsed.records), SendExitCode::Failed);
}

#[test]
fn errors_during_submission_fail_even_when_the_error_kind_is_usage() {
    for kind in ["bad_request", "not_found", "conflict", "internal"] {
        let error = json!({"type":"error","kind":kind,"message":"read failed",
            "conflict":(kind == "conflict").then_some("turn_id_used")});
        let parsed = parse(&[sending(), accepted(), error.clone()]);
        assert_eq!(
            derive_send_exit_code(&parsed.records),
            SendExitCode::Failed,
            "{kind}"
        );
        let before_identity = parse(&[error]);
        assert_eq!(
            derive_send_exit_code(&before_identity.records).as_i32(),
            if kind == "internal" { 1 } else { 2 }
        );
    }
    let mut values = vec![
        sending(),
        accepted(),
        head(false),
        step(
            2,
            0,
            finish(),
            Some(summary("completed", &finish())),
            "answer",
        ),
    ];
    values.push(json!({"type":"connection","status":"eof"}));
    assert_eq!(
        derive_send_exit_code(&parse(&values).records),
        SendExitCode::Failed
    );
    values[1] = json!({"type":"submit","stage":"receipt","turn_id":"t","result":"unknown","recovered":false});
    values.pop();
    assert_eq!(
        derive_send_exit_code(&parse(&values).records),
        SendExitCode::Failed
    );
}

#[test]
fn exit_code_follows_the_latest_value_of_the_last_step() {
    let requesting = json!({"progress":"requesting"});
    let accepted_turn = vec![sending(), accepted(), head(true), input_entry(1)];
    let with = |tail: Vec<Value>| [accepted_turn.clone(), tail].concat();
    let done = step(
        2,
        0,
        finish(),
        Some(summary("completed", &finish())),
        "answer",
    );
    let continued = step(2, 0, closed(json!({"end":"continue"})), None, "first");
    let next = step(
        3,
        1,
        requesting.clone(),
        Some(summary("failed", &requesting)),
        "",
    );
    for (name, values, expected, result) in [
        (
            "completed",
            with(vec![
                step(
                    2,
                    0,
                    requesting.clone(),
                    Some(summary("failed", &requesting)),
                    "",
                ),
                done.clone(),
            ]),
            0,
            Some("completed"),
        ),
        // 结局按 `node` 覆盖后的最新值计算，同一条目重复推送不改变结果。
        (
            "repeated_final_entry",
            with(vec![done.clone(), done.clone()]),
            0,
            Some("completed"),
        ),
        (
            "failed",
            with(vec![step(
                2,
                0,
                stop("provider_error"),
                Some(summary("failed", &stop("provider_error"))),
                "",
            )]),
            1,
            Some("failed"),
        ),
        (
            "cancelled",
            with(vec![step(
                2,
                0,
                stop("cancelled"),
                Some(summary("cancelled", &stop("cancelled"))),
                "",
            )]),
            2,
            Some("cancelled"),
        ),
        (
            "still_running",
            with(vec![continued.clone(), next.clone()]),
            1,
            None,
        ),
        (
            "owner_vanished",
            with(vec![continued.clone(), next.clone(), head(false)]),
            1,
            Some("failed"),
        ),
        (
            "completed_then_read_error",
            with(vec![
                done.clone(),
                json!({"type":"error","kind":"internal","message":"read failed"}),
            ]),
            1,
            Some("completed"),
        ),
        (
            "turn_id_conflict",
            vec![sending(), rejected("conflict", Some("turn_id_used"))],
            2,
            None,
        ),
        ("busy", vec![sending(), rejected("busy", None)], 1, None),
        (
            "not_accepted",
            vec![
                sending(),
                json!({"type":"submit","stage":"receipt","turn_id":"t","result":"not_accepted","recovered":true}),
            ],
            1,
            None,
        ),
        (
            "unknown",
            vec![
                sending(),
                json!({"type":"submit","stage":"receipt","turn_id":"t","result":"unknown","recovered":false}),
            ],
            1,
            None,
        ),
    ] {
        let parsed = parse(&values);
        let malformed = &parsed.malformed_lines;
        assert!(malformed.is_empty(), "{name}: {malformed:?}");
        assert_eq!(
            parsed.closed_result().map(|(_, _, outcome)| outcome),
            result,
            "{name}"
        );
        assert_eq!(
            derive_send_exit_code(&parsed.records).as_i32(),
            expected,
            "{name}"
        );
    }
    let last = step(
        3,
        1,
        finish(),
        Some(summary("completed", &finish())),
        "answer",
    );
    let parsed = parse(&with(vec![continued, last]));
    assert_eq!(parsed.closed_result(), Some(("s", "t", "completed")));
    assert_eq!(parsed.sending(), Some(("t", "s")));
    assert_eq!(parsed.accepted_session_id(), Some("s"));
    assert_eq!(parsed.reply_text(), "firstanswer");
}

#[test]
fn finish_summary_accepts_completed_warn_and_failed_error() {
    for (outcome, level, text, body, exit_code) in [
        (
            "completed",
            "warn",
            "模型达到输出上限，回复已截断",
            "半截回答",
            0,
        ),
        ("failed", "error", "模型未返回任何内容", "", 1),
        ("failed", "error", "模型回复已被内容过滤拦截", "半截正文", 1),
    ] {
        let summary =
            json!({"outcome":outcome,"notice":{"level":level,"text":text},"progress":finish()});
        let parsed = parse(&[
            sending(),
            accepted(),
            head(true),
            step(2, 0, finish(), Some(summary), body),
        ]);
        assert!(
            parsed.malformed_lines.is_empty(),
            "新结束规则应正常解析：{:?}",
            parsed.malformed_lines
        );
        assert_eq!(parsed.closed_result(), Some(("s", "t", outcome)));
        assert_eq!(derive_send_exit_code(&parsed.records).as_i32(), exit_code);
        assert_eq!(parsed.reply_text(), body);
    }
    for notice in [
        json!({"level":"error","text":"错误等级"}),
        json!({"level":"info","text":"错误等级"}),
        json!({"level":"warn","text":""}),
    ] {
        let mut summary = summary("completed", &finish());
        summary["notice"] = notice;
        assert!(parse_record(&step(2, 0, finish(), Some(summary), "正文")).is_err());
    }
}

#[test]
fn summaries_are_checked_and_only_the_last_step_carries_one() {
    let mut bad = Vec::new();
    for notice in [
        json!({"level":"info","text":"wrong"}),
        Value::Null,
        json!({"level":"error","text":""}),
    ] {
        let mut wrong = summary("failed", &stop("provider_error"));
        wrong["notice"] = notice;
        bad.push(step(2, 0, stop("provider_error"), Some(wrong), ""));
    }
    for (progress, outcome) in [(finish(), "cancelled"), (stop("cancelled"), "failed")] {
        bad.push(step(
            2,
            0,
            progress.clone(),
            Some(summary(outcome, &progress)),
            "",
        ));
    }
    let mut stale = step(2, 0, finish(), Some(summary("completed", &finish())), "");
    stale["summary"]["progress"] = json!({"progress":"requesting"});
    bad.push(stale);
    let continued = closed(json!({"end":"continue"}));
    bad.push(step(
        2,
        0,
        continued.clone(),
        Some(summary("completed", &finish())),
        "",
    ));
    bad.push(step(2, 0, finish(), None, ""));
    let mut detached = step(2, 0, finish(), Some(summary("completed", &finish())), "");
    detached["step"]["node"] = json!(9);
    bad.push(detached);
    let mut legacy_ordinal = step(3, 1, finish(), Some(summary("completed", &finish())), "");
    legacy_ordinal["ordinal"] = json!(1);
    bad.push(legacy_ordinal);
    let mut legacy_content = step(2, 0, continued.clone(), None, "");
    legacy_content["content"] = json!({"kind": "step"});
    bad.push(legacy_content);
    let mut missing_agent_name = step(2, 0, continued.clone(), None, "");
    missing_agent_name
        .as_object_mut()
        .unwrap()
        .remove("agent_name");
    bad.push(missing_agent_name);
    let mut unexpected_agent_name = step(3, 1, finish(), Some(summary("completed", &finish())), "");
    unexpected_agent_name["agent_name"] = json!("reader");
    bad.push(unexpected_agent_name);
    let mut input_with_ordinal = input_entry(1);
    input_with_ordinal["ordinal"] = json!(1);
    bad.push(input_with_ordinal);
    let mut empty_op = context_op_entry(1, 0);
    empty_op["op"]["edits"] = json!([]);
    bad.push(empty_op);
    let mut mislabeled = step(2, 0, finish(), Some(summary("completed", &finish())), "");
    mislabeled["kind"] = json!("input");
    bad.push(mislabeled);
    for value in bad {
        let parsed = parse(&[
            sending(),
            accepted(),
            head(true),
            input_entry(1),
            value.clone(),
        ]);
        assert_eq!(parsed.malformed_lines.len(), 1, "不应接受畸形记录 {value}");
        assert_ne!(derive_send_exit_code(&parsed.records).as_i32(), 0);
    }

    // 合法的 context_op 条目与无 turn_id 的非根位置会话头（如停在 Input/ContextOp 节点）应正常解析。
    let parsed_op = parse_record(&context_op_entry(2, 1)).expect("合法 context_op 应成功解析");
    assert!(matches!(
        parsed_op,
        SendRecord::Entry(ref entry)
            if entry.turn_id.is_none()
                && matches!(&entry.content, EntryContent::ContextOp { channel } if channel == "cli")
    ));
    let mut input_pos_head = head(false);
    input_pos_head["position"] = json!(1);
    input_pos_head["turn_id"] = Value::Null;
    assert!(
        parse_record(&input_pos_head).is_ok(),
        "停在 Input/ContextOp 位置且无执行者时允许 turn_id 为 null"
    );
    let mut owner_without_turn = input_pos_head.clone();
    owner_without_turn["owner"] = json!(true);
    assert!(
        parse_record(&owner_without_turn).is_err(),
        "存在执行者时会话头必须携带 turn_id"
    );
}

#[test]
fn unknown_and_malformed_records_remain_observable() {
    let parsed = parse_send_stdout(
        b"{\"type\":\"future\",\"x\":4}\n{\"type\":\"text\",\"node\":\"x\"}\n{\"kind\":\"error\"}\n\xff\n",
        Some(0),
    );
    assert!(
        matches!(&parsed.records[..], [SendRecord::Unknown { type_name, raw }] if type_name == "future" && raw["x"] == 4)
    );
    assert_eq!(parsed.malformed_lines.len(), 3);
    assert_eq!(parsed.malformed_lines[2].raw, vec![255]);
}

#[test]
fn retry_notice_requires_warn_and_an_unsigned_delay() {
    let mut entry = step(2, 0, finish(), Some(summary("completed", &finish())), "");
    let notice =
        json!({"attempt":0,"delay_ms":10,"notice":{"level":"warn","text":"provider diagnostic"}});
    entry["retries"] = json!([notice]);
    let parsed = parse(std::slice::from_ref(&entry));
    assert!(
        parsed.malformed_lines.is_empty(),
        "{:?}",
        parsed.malformed_lines
    );
    assert_eq!(
        parsed.entries()[0].step().unwrap().retries,
        vec![RetryNotice {
            attempt: 0,
            delay_ms: 10,
            text: "provider diagnostic".into()
        }]
    );
    for (field, invalid) in [
        ("delay_ms", Value::Null),
        ("delay_ms", json!(-1)),
        ("notice", json!({"level":"error","text":"wrong"})),
        ("notice", json!({"level":"warn","text":7})),
    ] {
        let mut bad = entry.clone();
        bad["retries"][0][field] = invalid;
        assert_eq!(parse(&[bad]).malformed_lines.len(), 1);
    }
}

#[test]
fn conflict_reason_accompanies_exactly_the_conflict_kind() {
    for (kind, conflict, valid) in [
        ("conflict", Some("session_exists"), true),
        ("conflict", None, false),
        ("conflict", Some("other"), false),
        ("busy", Some("turn_id_used"), false),
        ("busy", None, true),
    ] {
        let parsed = parse(&[rejected(kind, conflict)]);
        assert_eq!(
            parsed.malformed_lines.is_empty(),
            valid,
            "{kind} {conflict:?}"
        );
    }
    // 拒绝只在 `sending` 之后紧跟一条 `rejected` 回执、没有别的记录时成立。
    let busy = parse(&[sending(), rejected("busy", None)]);
    assert_eq!(
        busy.rejection().map(|error| error.kind.as_str()),
        Some("busy")
    );
    let extra = json!({"type":"error","kind":"busy","message":"rejected"});
    assert!(
        parse(&[sending(), rejected("busy", None), extra.clone()])
            .rejection()
            .is_none()
    );
    let partial = format!("{}\n{extra}\n", sending());
    assert!(
        parse_send_stdout(partial.as_bytes(), None)
            .rejection()
            .is_none()
    );
}

#[test]
fn view_state_appends_text_and_rejects_regression() {
    let text = |offset: u64, segments: Value| {
        parse_record(
            &json!({"type":"text","node":2,"attempt":0,"offset":offset,"segments":segments}),
        )
        .unwrap()
    };
    let mut view = ViewState::default();
    view.apply(&text(0, json!([{"kind":"text","text":"中a"}])))
        .unwrap();
    view.apply(&text(
        4,
        json!([{"kind":"text","text":"b"},{"kind":"reasoning","text":"r"}]),
    ))
    .unwrap();
    assert_eq!(
        view.texts[&(2, 0)],
        vec![
            Segment {
                kind: SegmentKind::Text,
                text: "中ab".into()
            },
            Segment {
                kind: SegmentKind::Reasoning,
                text: "r".into()
            },
        ]
    );
    assert!(
        view.apply(&text(5, json!([{"kind":"text","text":"x"}])))
            .is_err()
    );
    // 同一连接内已收到文字后，偏移不会再从 0 开始。
    assert!(
        view.apply(&text(0, json!([{"kind":"text","text":"x"}])))
            .is_err()
    );
    let done = parse_record(&step(
        2,
        0,
        finish(),
        Some(summary("completed", &finish())),
        "",
    ))
    .unwrap();
    let requesting = json!({"progress":"requesting"});
    let earlier = parse_record(&step(
        2,
        0,
        requesting.clone(),
        Some(summary("failed", &requesting)),
        "",
    ))
    .unwrap();
    view.apply(&done).unwrap();
    assert!(view.apply(&earlier).is_err());
    let mut replaced = head(false);
    replaced["path_replaced"] = json!(true);
    view.apply(&parse_record(&replaced).unwrap()).unwrap();
    assert!(view.entries.is_empty() && view.texts.is_empty());
}

#[test]
fn view_state_keeps_written_facts_and_allows_repeated_values() {
    let executing = json!({"progress":"executing"});
    let attempt = json!({"attempt":0,"origin":{"protocol":"chat-completions","provider_id":"primary"},"usage":null,"usage_kind":"partial","cost":null,
        "progress":{"progress":"ended","end":{"end":"completed"},"diagnostic":null},
        "end":{"end":"completed","step":{"turn_id":"t","model_step_ordinal":0}},"retry_delay_ms":null});
    let slot = |id: &str, state: &str, outcome: &str| {
        json!({"invocation_id":id,"binding":{"method":"observe__workspace"},
            "progress":{"state":state},"outcome":outcome,"reason":null})
    };
    let mut base = step(
        2,
        0,
        executing.clone(),
        Some(summary("failed", &executing)),
        "reply",
    );
    base["step"]["attempts"] = json!([attempt]);
    base["step"]["slots"] = json!([
        slot("a", "terminal", "succeeded"),
        slot("b", "registered", "not_executed")
    ]);
    for exact in [true, false] {
        let mut metered = base.clone();
        metered["step"]["attempts"][0]["usage_kind"] = json!("complete");
        metered["step"]["attempts"][0]["cost"] = json!({"usd":0.125,"exact":exact});
        assert!(parse_record(&metered).is_ok(), "{metered}");
    }
    for (field, value, error) in [
        ("usage_kind", json!("unknown"), "无效的 `usage_kind`"),
        ("cost", json!({"usd":-1.0,"exact":true}), "无效的 `cost`"),
        ("cost", json!({"usd":0.0,"exact":"yes"}), "无效的 `cost`"),
    ] {
        let mut invalid = base.clone();
        invalid["step"]["attempts"][0][field] = value;
        assert_eq!(parse_record(&invalid).unwrap_err(), error);
    }
    let invalid_origins = [
        (json!(null), "字段 `protocol` 必须为字符串"),
        (json!("open_ai_compatible"), "字段 `protocol` 必须为字符串"),
        (
            json!({"provider_id":"primary"}),
            "字段 `protocol` 必须为字符串",
        ),
        (
            json!({"protocol":"chat-completions"}),
            "字段 `provider_id` 必须为字符串",
        ),
        (
            json!({"protocol":"unknown","provider_id":"primary"}),
            "未知的尝试协议",
        ),
        (
            json!({"protocol":"chat-completions","provider_id":"Bad_id"}),
            "无效的尝试 provider 标识",
        ),
    ];
    let mut without_reply = step(
        2,
        0,
        stop("process_exit"),
        Some(summary("failed", &stop("process_exit"))),
        "",
    );
    let stopped = json!({"progress":"ended","end":{"end":"stopped","partial_text":null,"cause":{"cause":"process_exit"}},"diagnostic":null});
    without_reply["step"]["attempts"] = base["step"]["attempts"].clone();
    without_reply["step"]["attempts"][0]["progress"] = stopped;
    without_reply["step"]["attempts"][0]["end"] = json!({"end":"stopped","partial_text":null,"cause":{"cause":"process_exit"},"diagnostic":null});
    assert!(parse_record(&without_reply).is_ok());
    for (origin, error) in &invalid_origins {
        let mut invalid = without_reply.clone();
        invalid["step"]["attempts"][0]["origin"] = origin.clone();
        assert_eq!(parse_record(&invalid).unwrap_err(), *error, "{origin}");

        let mut invalid = base.clone();
        invalid["reply"]["assistant"]["provider_origin"] = origin.clone();
        invalid["step"]["attempts"][0]["origin"] = origin.clone();
        assert_eq!(parse_record(&invalid).unwrap_err(), *error, "{origin}");
    }
    for origin in [
        json!({"protocol":"chat-completions","provider_id":"other"}),
        json!({"protocol":"anthropic-messages","provider_id":"primary"}),
    ] {
        let mut invalid = base.clone();
        invalid["reply"]["assistant"]["provider_origin"] = origin;
        assert_eq!(
            parse_record(&invalid).unwrap_err(),
            "回复来源与已完成尝试不一致"
        );
    }
    for progress in [
        json!({"progress":"sent"}),
        without_reply["step"]["attempts"][0]["progress"].clone(),
    ] {
        let mut invalid = base.clone();
        invalid["step"]["attempts"][0]["progress"] = progress.clone();
        if progress["progress"] == "ended" {
            invalid["step"]["attempts"][0]["end"] =
                without_reply["step"]["attempts"][0]["end"].clone();
        }
        assert_eq!(
            parse_record(&invalid).unwrap_err(),
            "携带回复时必须存在已完成的尝试",
            "step: {progress}"
        );
    }
    let parsed = |value: &Value| parse_record(value).unwrap();
    // 记录去掉 `type` 后就是历史查询给出的同一个 `Entry`。
    let SendRecord::Entry(entry) = parsed(&base) else {
        panic!("预期解析为条目记录");
    };
    let mut stored = base.clone();
    stored.as_object_mut().unwrap().remove("type");
    assert_eq!(entry.raw, stored);
    assert_eq!(parse_entry(&stored).unwrap(), *entry);
    let mut view = ViewState::default();
    view.apply(&parsed(&base)).unwrap();
    // 同一个值重推，以及尚未终态的槽位前进，都是延续。
    view.apply(&parsed(&base)).unwrap();
    let mut started = base.clone();
    started["step"]["slots"][1] = slot("b", "started", "indeterminate");
    view.apply(&parsed(&started)).unwrap();
    for (pointer, changed) in [
        ("/step/attempts/0/retry_delay_ms", json!(5)),
        ("/step/slots/0/outcome", json!("failed")),
        ("/step/slots/1/progress/state", json!("registered")),
        (
            "/reply/assistant/parts/0/semantic/text/text",
            json!("rewritten"),
        ),
    ] {
        let mut value = started.clone();
        *value.pointer_mut(pointer).unwrap() = changed;
        assert!(view.clone().apply(&parsed(&value)).is_err(), "{pointer}");
    }
}

#[test]
fn receipt_violations_preserve_command_evidence() {
    for (records, reason) in [
        (vec![sending()], "预期恰好一条提交回执，实际收到 0 条"),
        (
            vec![sending(), accepted(), accepted()],
            "预期恰好一条提交回执，实际收到 2 条",
        ),
    ] {
        let stdout = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes();
        let stderr = b"submission diagnostic\n".to_vec();
        let command = CommandOutcome {
            stdout: stdout.clone(),
            stderr: stderr.clone(),
            stdout_complete: true,
            stderr_complete: true,
            termination: Some(crate::ProcessTermination::Exited(0)),
            interventions: Vec::new(),
            cleanup: crate::ProcessGroupCleanup::default(),
        };
        let parsed = parse_send_stdout(&command.stdout, command.exit_code());
        let execution = SendExecution { command, parsed };
        assert_eq!(execution.command.stdout, stdout);
        assert_eq!(execution.command.stderr, stderr);
        assert_eq!(execution.command.exit_code(), Some(0));
        assert_eq!(execution.records.len(), records.len());
        assert!(execution.command.is_clean_exit(0));
        assert!(!execution.is_clean_exit(0));
        assert_eq!(execution.clean_exit_code(), None);
        assert!(
            execution.summary().contains(reason),
            "{}",
            execution.summary()
        );
        assert!(!execution.summary().contains("submission diagnostic"));
    }
}

#[test]
fn json_output_requires_exactly_one_receipt_for_the_sending_identity() {
    let sending =
        serde_json::json!({"type":"submit","stage":"sending","turn_id":"t","session_id":"s"});
    let receipt = serde_json::json!({"type":"submit","stage":"receipt","turn_id":"t","result":"not_accepted","recovered":false});
    let other = serde_json::json!({"type":"submit","stage":"receipt","turn_id":"other","result":"unknown","recovered":false});
    for (records, error) in [
        (
            vec![sending.clone()],
            Some(SubmissionReceiptError::ReceiptCount { actual: 0 }),
        ),
        (vec![sending.clone(), receipt.clone()], None),
        (
            vec![sending.clone(), receipt.clone(), receipt.clone()],
            Some(SubmissionReceiptError::ReceiptCount { actual: 2 }),
        ),
        (
            vec![sending.clone(), other],
            Some(SubmissionReceiptError::TurnIdMismatch),
        ),
        (
            vec![sending.clone(), sending, receipt.clone()],
            Some(SubmissionReceiptError::SendingCount { actual: 2 }),
        ),
        (
            vec![serde_json::json!({"type":"connection","status":"eof"})],
            None,
        ),
    ] {
        let stdout = records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes();
        for code in [0, 1, 2] {
            let parsed = parse_send_stdout(&stdout, Some(code));
            assert_eq!(parsed.receipt_error, error, "{records:?}");
            let execution = SendExecution {
                command: CommandOutcome {
                    stdout: stdout.clone(),
                    stderr: Vec::new(),
                    stdout_complete: true,
                    stderr_complete: true,
                    termination: Some(crate::ProcessTermination::Exited(code)),
                    interventions: Vec::new(),
                    cleanup: crate::ProcessGroupCleanup::default(),
                },
                parsed,
            };
            assert_eq!(
                execution.is_clean_exit(code),
                error.is_none(),
                "{}",
                execution.summary()
            );
        }
        // 进程被杀时这些序列都可以作为部分输出保留。
        let partial = parse_send_stdout(&stdout, None);
        assert!(partial.malformed_lines.is_empty());
        assert_eq!(partial.receipt_error, None);
    }
}

#[test]
fn configure_records_head_settings_version_and_settings_changed_conflict_parse() {
    let draft_head = json!({
        "session_id": "s",
        "position": 0,
        "agent": "reader",
        "model": null,
        "provider": null,
        "effort": null,
        "settings_version": settings_version(),
        "turn_id": null,
        "owner": false,
        "diagnostic": null,
        "path_replaced": false
    });
    let configured = json!({
        "type": "configure",
        "session_id": "s",
        "result": "configured",
        "head": draft_head,
        "adjustment": {"from": "high", "to": null}
    });
    assert_eq!(
        parse_record(&configured).expect("解析 configured 记录"),
        SendRecord::Configure(ConfigureRecord {
            session_id: "s".into(),
            result: ConfigureResult::Configured {
                head: Box::new(Head {
                    session_id: "s".into(),
                    position: 0,
                    agent: "reader".into(),
                    model: None,
                    provider: None,
                    effort: None,
                    settings_version: settings_version(),
                    turn_id: None,
                    owner: false,
                    diagnostic: None,
                    path_replaced: false,
                    has_older: None,
                }),
                adjustment: Some(EffortAdjustment {
                    from: Some("high".into()),
                    to: None,
                }),
            },
        })
    );

    let mut head_with_older = draft_head.clone();
    head_with_older["type"] = json!("head");
    head_with_older["has_older"] = json!(true);
    assert!(matches!(
        parse_record(&head_with_older).expect("解析带 has_older 的会话头"),
        SendRecord::Head(ref parsed) if parsed.has_older == Some(true)
    ));

    let position_changed = parse(&[sending(), rejected("conflict", Some("position_changed"))]);
    assert!(
        position_changed.malformed_lines.is_empty(),
        "position_changed 应是合法冲突原因：{:?}",
        position_changed.malformed_lines
    );
    assert_eq!(
        position_changed
            .rejection()
            .and_then(|e| e.conflict.as_deref()),
        Some("position_changed")
    );

    let cfg_rejected = json!({
        "type": "configure",
        "session_id": "s",
        "result": "rejected",
        "error": {"kind": "bad_request", "message": "bad profile"}
    });
    let seq = parse(&[sending(), cfg_rejected, rejected("bad_request", None)]);
    assert!(seq.malformed_lines.is_empty(), "{:?}", seq.malformed_lines);
    assert_eq!(seq.type_sequence(), vec!["submit", "configure", "submit"]);
    assert_eq!(
        seq.rejection().map(|e| e.kind.as_str()),
        Some("bad_request"),
        "带 configure 记录的拒绝序列也应提取拒绝错误"
    );

    let cfg_unknown = json!({
        "type": "configure",
        "session_id": "s",
        "result": "unknown",
        "error": {"kind": "transport", "message": "eof"}
    });
    assert!(matches!(
        parse_record(&cfg_unknown).expect("解析 unknown configure 记录"),
        SendRecord::Configure(ConfigureRecord {
            result: ConfigureResult::Unknown(Some(_)),
            ..
        })
    ));

    let settings_changed = parse(&[sending(), rejected("conflict", Some("settings_changed"))]);
    assert!(
        settings_changed.malformed_lines.is_empty(),
        "settings_changed 应是合法冲突原因：{:?}",
        settings_changed.malformed_lines
    );
    assert_eq!(
        settings_changed
            .rejection()
            .and_then(|e| e.conflict.as_deref()),
        Some("settings_changed")
    );

    // `model` 与 `provider` 必须同时为字符串或同时为 `null`。
    let mut half_model = draft_head;
    half_model["type"] = json!("head");
    half_model["model"] = json!("m");
    assert!(parse_record(&half_model).is_err());
}

#[test]
fn stopped_partial_text_requires_explicit_valid_and_matching_fields() {
    let mut base = step(
        2,
        0,
        stop("cancelled"),
        Some(summary("cancelled", &stop("cancelled"))),
        "",
    );
    base["step"]["attempts"] = json!([{
        "attempt":0,"origin":{"protocol":"chat-completions","provider_id":"primary"},
        "usage":null,"usage_kind":"partial","cost":null,"retry_delay_ms":null,
        "progress":{"progress":"ended","end":{"end":"stopped","cause":{"cause":"cancelled"},"partial_text":null},"diagnostic":null},
        "end":{"end":"stopped","cause":{"cause":"cancelled"},"diagnostic":null,"partial_text":null}
    }]);
    for partial in [Value::Null, json!("首行\n末行")] {
        let mut valid = base.clone();
        valid["step"]["attempts"][0]["end"]["partial_text"] = partial.clone();
        valid["step"]["attempts"][0]["progress"]["end"]["partial_text"] = partial;
        assert!(parse_record(&valid).is_ok(), "{valid}");
    }
    for path in ["/step/attempts/0/end", "/step/attempts/0/progress/end"] {
        for partial in [
            None,
            Some(json!("")),
            Some(json!(5)),
            Some(json!("不同正文")),
        ] {
            let mut invalid = base.clone();
            let end = invalid.pointer_mut(path).unwrap().as_object_mut().unwrap();
            if let Some(partial) = partial {
                end.insert("partial_text".into(), partial);
            } else {
                end.remove("partial_text");
            }
            assert!(
                parse_record(&invalid).is_err(),
                "必须拒绝无效或不一致的部分正文：{invalid}"
            );
        }
    }
}
