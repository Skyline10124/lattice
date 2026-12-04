// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! provider 失败、`SIGINT`、截止时间超时、文件不回滚与会话忙拒绝的真实二进制场景。
mod support;
use lattice_system_harness::{
    AssertError, FAKE_API_KEY, FakeLlmServer, HarnessIntervention, ProcessTermination,
    ProviderFixture, SendExecution, SessionSendDriver, SseScript,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use support::*;

fn final_turn(outcome: &SendExecution) -> Value {
    live_turn(outcome)
}
fn failed(outcome: &SendExecution, cause: &str) -> Result<(), AssertError> {
    assert_clean_send(outcome)?;
    assert_accepted_and_closed(outcome)?;
    let turn = final_turn(outcome);
    let end = &turn["steps"].as_array().unwrap().last().unwrap()["end"];
    require(
        outcome.command.is_clean_exit(1)
            && turn["summary"]["outcome"] == "failed"
            && turn["summary"]["notice"]["level"] == "error",
        "失败轮次应以错误级别提示和退出码 1 收束",
    )?;
    require(
        end["end"] == "stop" && end["cause"]["cause"] == cause,
        format!("停止原因应为 {cause}：{end}"),
    )
}
fn finish_failure(
    mut evidence: lattice_system_harness::ScenarioEvidence,
    send: &SessionSendDriver<'_>,
    commands: &[(&str, &lattice_system_harness::CommandOutcome)],
    captures: Vec<lattice_system_harness::CapturedRequest>,
    result: Result<(), AssertError>,
    test: &str,
) {
    for (label, command) in commands {
        evidence.record_command(*label, command);
    }
    evidence.record_captures(captures);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        result.unwrap();
        record_session(
            send,
            &mut evidence,
            send.session_id().unwrap(),
            serde_json::json!({"test":test,"commands":commands.iter().map(|(label, _)| *label).collect::<Vec<_>>()}),
        );
    }));
    finish_recorded(evidence, result);
}

fn provider_failure(name: &str, test: &str, script: SseScript, partial: bool) {
    let driver = driver();
    let (world, spec) = direct_world(
        name,
        "failure",
        "[llm.retry]\nmax_retries = 0\ninitial_delay_ms = 1\nmax_delay_ms = 1\n",
    );
    world.budget(&spec);
    world.start_daemon().expect("显式启动后台");
    let server = wire_fake_llm(&world, "failure", script);
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
    let outcome = send.send("trigger failure").unwrap();
    let detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let result = (|| {
        failed(&outcome, "provider_error")?;
        require(
            server.captured_requests().len() == 1,
            "禁用重试时不得再次请求 provider",
        )?;
        require(detail.is_clean_exit(0), "失败轮次仍应可正常读取")?;
        let persisted: Value = serde_json::from_slice(&detail.stdout).unwrap();
        require(
            persisted["steps"][0]["attempts"][0]["origin"]
                == serde_json::json!({"protocol":"chat-completions","provider_id":"local"}),
            "失败尝试应记录协议类型与 provider 标识",
        )?;
        require(
            same_turn(&final_turn(&outcome), &persisted),
            "重新读取的轮次详情应与实时步骤条目一致",
        )?;
        let entries = outcome.entries();
        let entry = entries
            .iter()
            .find(|entry| entry.step().is_some())
            .expect("即使尝试失败，预留的步骤条目也必须持久化");
        require(
            outcome.reply_text().is_empty() && entry.raw.get("reply").is_none_or(Value::is_null),
            "失败尝试不得产生完整回复",
        )?;
        let expected = if partial {
            json!("partial")
        } else {
            Value::Null
        };
        require(
            persisted["steps"][0]["attempts"][0]["end"]["partial_text"] == expected
                && entry.raw["step"]["attempts"][0]["end"]["partial_text"] == expected,
            "实时持久条目与轮次查询应保留停止正文",
        )?;
        let view = outcome
            .view()
            .map_err(|e| AssertError::StdoutMissing { expected: e })?;
        let text: String = view
            .texts
            .values()
            .flatten()
            .map(|segment| segment.text.as_str())
            .collect();
        require(
            if partial {
                "partial".starts_with(&text)
            } else {
                text.is_empty()
            },
            "实时文本只能是持久正文的前缀",
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[
            ("触发 provider 失败发送", &outcome.command),
            ("查询失败轮次详情", &detail),
        ],
        server.captured_requests(),
        result,
        test,
    );
}
#[cfg(feature = "fake-tools")]
#[test]
fn reported_usage_survives_failed_attempt_and_retry_without_partial_reply() {
    use serde_json::json;
    let driver = driver();
    let (world, spec) = direct_world(
        "failure-usage-retry",
        "failure",
        "[llm.retry]\nmax_retries = 1\ninitial_delay_ms = 1\nmax_delay_ms = 1\n",
    );
    world.set_env("LATTICE_TEST_TOOLS", "read_note");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带测试工具的后台");
    let usage = json!({"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":200,"cache_creation_input_tokens":100},"completion_tokens_details":{"reasoning_tokens":20}});
    let priced = |script| SseScript::WithUsage {
        script: Box::new(script),
        usage: lattice_system_harness::NativeUsage::ChatCompletions(usage.clone()),
    };
    let (server, gate) = wire_gated_fake_llm(
        &world,
        "failure",
        sequence(vec![
            SseScript::Chunks {
                chunks: vec![
                    json!({"choices":[{"delta":{"content":"partial"}}],"usage":usage}),
                    json!({"error":{"type":"server_error","message":"retry this attempt"}}),
                ],
            },
            priced(tool_call(
                "call",
                "read_note",
                r#"{"action":"read","value":{"note":"persisted tool result"}}"#,
            )),
            priced(SseScript::plain("complete")),
        ]),
    );
    let configuration = world.home().join(".lattice/providers.toml");
    let baseline = std::fs::read_to_string(&configuration).unwrap();
    let set_price = |prices: &str| {
        std::fs::write(
            &configuration,
            format!("{baseline}\n[providers.local.models.failure.cost]\n{prices}\n"),
        )
        .unwrap();
    };
    set_price("input = 99\noutput = 99");
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
    let running = send
        .spawn("retry after reporting usage, then read notes.txt")
        .unwrap();
    for (count, prices) in [
        (
            1,
            "input = 2\noutput = 10\ncache_read = 0.5\ncache_write = 3",
        ),
        (2, "input = 2"),
        (3, "input = 4\noutput = 20\ncache_read = 1\ncache_write = 6"),
    ] {
        gate.wait_until_stalled(count, running.remaining_timeout(Duration::from_secs(30)))
            .unwrap();
        set_price(prices);
        gate.release_next(running.remaining_timeout(Duration::from_secs(30)))
            .unwrap();
    }
    let outcome = send.wait_spawned(running).unwrap();
    let detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    set_price("input = 6\noutput = 30\ncache_read = 1.5\ncache_write = 9");
    let stopped = send.run_command(&["daemon", "stop"]).unwrap();
    world.daemon_departed().unwrap();
    world.start_daemon().expect("显式重启后台");
    let reopened = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let running = send.spawn("use the latest price").unwrap();
    gate.wait_until_stalled(4, running.remaining_timeout(Duration::from_secs(30)))
        .unwrap();
    gate.release_next(running.remaining_timeout(Duration::from_secs(30)))
        .unwrap();
    let next = send.wait_spawned(running).unwrap();
    let next_detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            next.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let old_detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let result = (|| {
        assert_clean_send(&outcome)?;
        assert_clean_send(&next)?;
        require(next.is_clean_exit(0), "后续新轮次退出码应为 0")?;
        require(
            outcome.has_completed()
                && next.has_completed()
                && server.captured_requests().len() == 4,
            "失败尝试应重试一次、完成工具步骤，并在重开后发出一次新请求",
        )?;
        require(
            [&detail, &stopped, &reopened, &next_detail, &old_detail]
                .iter()
                .all(|command| command.is_clean_exit(0)),
            "查询、停止后台与重开查询均应成功退出",
        )?;
        let saved: Value = serde_json::from_slice(&detail.stdout).unwrap();
        let attempts = saved["steps"][0]["attempts"].as_array().unwrap();
        require(
            attempts.len() == 2
                && attempts[0]["usage"]
                    == json!({"input":1000,"cache_read":200,"cache_write":100,"output":100,"reasoning":20})
                && attempts[0]["usage_kind"] == "partial"
                && attempts[0]["cost"]["exact"] == false
                && attempts[0]["cost"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0028).abs() < 1e-15)
                && attempts[1]["usage_kind"] == "complete"
                && attempts[1]["cost"]["exact"] == false
                && attempts[1]["cost"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0014).abs() < 1e-15),
            "中断尝试应记为部分用量；缺失单价仅省略对应计费项而不丢失已上报用量",
        )?;
        require(
            saved["steps"][1]["attempts"][0]["usage_kind"] == "complete"
                && saved["steps"][1]["attempts"][0]["cost"]["exact"] == true
                && saved["steps"][1]["attempts"][0]["cost"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0056).abs() < 1e-15),
            "下一步应按其结束时刻生效的单价计费",
        )?;
        require(
            saved["usage"]["partial_attempts"] == 1
                && saved["usage"]["kind"] == "partial"
                && saved["usage"]["cost"]["unknown_attempts"] == 0
                && saved["usage"]["cost"]["known"]["exact"] == false
                && saved["usage"]["cost"]["known"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0098).abs() < 1e-15),
            "费用汇总应独立于词元完整性标志累计",
        )?;
        require(
            saved == serde_json::from_slice::<Value>(&reopened.stdout).unwrap()
                && saved == serde_json::from_slice::<Value>(&old_detail.stdout).unwrap(),
            "修改单价、重开后台与执行新尝试都不得改写既有费用记录",
        )?;
        let latest: Value = serde_json::from_slice(&next_detail.stdout).unwrap();
        require(
            latest["steps"][0]["attempts"][0]["usage_kind"] == "complete"
                && latest["steps"][0]["attempts"][0]["cost"]["exact"] == true
                && latest["steps"][0]["attempts"][0]["cost"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0084).abs() < 1e-15),
            "重开后台后的新尝试应按最新单价计费",
        )?;
        let entries = outcome.entries();
        let entry = entries.iter().find(|entry| entry.step().is_some()).unwrap();
        let reply = &entry.raw["reply"]["assistant"];
        require(
            saved["steps"][0]["end"]["end"] == "continue"
                && reply.is_object()
                && !reply.to_string().contains("partial"),
            "失败尝试的部分正文不得混入完整回复",
        )?;
        require(
            same_turn(&final_turn(&outcome), &saved),
            "实时条目应与持久化尝试记录一致",
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[
            ("含重试与计费的首轮发送", &outcome.command),
            ("查询首轮详情", &detail),
            ("停止后台", &stopped),
            ("后台重开后查询首轮详情", &reopened),
            ("重开后发送新轮次", &next.command),
            ("查询新轮次详情", &next_detail),
            ("再次核对首轮详情", &old_detail),
        ],
        server.captured_requests(),
        result,
        "reported_usage_survives_failed_attempt_and_retry_without_partial_reply",
    );
}

#[test]
fn direct_failure_http_error_no_retry_commits_error() {
    provider_failure(
        "direct-failure-http-error",
        "direct_failure_http_error_no_retry_commits_error",
        SseScript::HttpError {
            status: 500,
            body: r#"{"error":{"message":"provider down"}}"#.into(),
        },
        false,
    );
}
#[test]
fn direct_failure_disconnect_before_output_commits_error() {
    provider_failure(
        "direct-failure-disc-pre",
        "direct_failure_disconnect_before_output_commits_error",
        SseScript::Disconnect {
            chunks_before_drop: vec![],
        },
        false,
    );
}
#[test]
fn direct_failure_disconnect_after_partial_token_commits_error() {
    stopped_partial_across_views(false, false);
}
#[test]
fn direct_failure_malformed_sse_commits_error() {
    provider_failure(
        "direct-failure-malformed",
        "direct_failure_malformed_sse_commits_error",
        SseScript::IllegalResponse {
            body: "not json at all".into(),
        },
        false,
    );
}
#[test]
fn direct_failure_sigint_while_stalled_commits_cancelled() {
    stopped_after_reported_usage(false);
}

#[test]
fn direct_failure_profile_deadline_while_stalled_commits_error() {
    let driver = driver();
    let (world, spec) = direct_world(
        "direct-failure-deadline-stall",
        "deadline",
        "[llm]\ntimeout_secs = 1\n",
    );
    world.budget(&spec);
    world.start_daemon().expect("显式启动后台");
    // 整份响应的闸门在发送响应头之前等待，用来覆盖连接打开阶段的截止时间轮询。
    let (server, gate) = wire_gated_fake_llm(&world, "deadline", SseScript::plain("never-served"));
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "deadline");
    let running = send
        .spawn("wait for response headers then deadline")
        .unwrap();
    gate.wait_until_stalled(1, running.remaining_timeout(Duration::from_secs(30)))
        .unwrap();
    let outcome = send.wait_spawned(running).unwrap();
    let result = (|| {
        failed(&outcome, "deadline")?;
        require(
            outcome.reply_text().is_empty() && server.captured_requests().len() == 1,
            "等待响应头超时应只发出一次请求且无回复文本",
        )?;
        let turn = final_turn(&outcome);
        let attempts = turn["steps"][0]["attempts"].as_array().unwrap();
        require(
            attempts.len() == 1
                && attempts[0]["usage"].is_null()
                && attempts[0]["usage_kind"] == "partial"
                && attempts[0]["cost"].is_null(),
            "响应打开阶段超时不应包含已上报用量或估算费用",
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[("等待响应头超时轮次发送", &outcome.command)],
        server.captured_requests(),
        result,
        "direct_failure_profile_deadline_while_stalled_commits_error",
    );
}

#[test]
fn direct_failure_deadline_after_reported_usage_preserves_cost() {
    stopped_after_reported_usage(true);
}

fn stopped_after_reported_usage(deadline: bool) {
    let (prefix, agent, test) = if deadline {
        (
            "direct-failure-deadline-usage",
            "deadline",
            "direct_failure_deadline_after_reported_usage_preserves_cost",
        )
    } else {
        (
            "direct-failure-sigint-stall",
            "cancel",
            "direct_failure_sigint_while_stalled_commits_cancelled",
        )
    };
    let driver = driver();
    // 请求预算需容纳分段交付与公开观察确认，再在终态帧被阻塞时等待截止时间到期。
    let (world, spec) = direct_world(
        prefix,
        agent,
        if deadline {
            "[llm]\ntimeout_secs = 5\n"
        } else {
            ""
        },
    );
    world.budget(&spec);
    world.start_daemon().expect("显式启动后台");
    let (server, gate) = FakeLlmServer::start_segmented(
        SseScript::Chunks { chunks: vec![
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":200,"cache_creation_input_tokens":100},"completion_tokens_details":{"reasoning_tokens":20}}}),
            json!({"choices":[{"delta":{"content":"usage-delivered"}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
        ] },
        spec.step_timeout(),
    ).unwrap();
    world
        .wire_provider(
            ProviderFixture::chat_completions(agent),
            &server,
            FAKE_API_KEY,
        )
        .unwrap();
    let configuration = world.home().join(".lattice/providers.toml");
    let source = std::fs::read_to_string(&configuration).unwrap();
    std::fs::write(&configuration, format!("{source}\n[providers.local.models.{agent}.cost]\ninput = 2\noutput = 10\ncache_read = 0.5\ncache_write = 3\n")).unwrap();
    let mut evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, agent);
    let mut running = send.spawn("report usage then stall").unwrap();
    gate.wait_until_stalled(1, running.remaining_timeout(Duration::from_secs(30)))
        .unwrap();
    let list = send.run_command(&["--json", "session", "list"]).unwrap();
    assert!(list.is_clean_exit(0), "{}", list.summary());
    let sessions: Value = serde_json::from_slice(&list.stdout).unwrap();
    let [session] = sessions.as_array().unwrap().as_slice() else {
        panic!("{sessions}")
    };
    let sid = session["session_id"].as_str().unwrap();
    let mut watcher = Watcher::open(
        &world,
        running.remaining_timeout(Duration::from_secs(30)),
        sid,
    );
    watcher.initial();
    for delivered in 1..=2 {
        gate.release_next(running.remaining_timeout(Duration::from_secs(30)))
            .unwrap();
        gate.wait_until_stalled(
            delivered + 1,
            running.remaining_timeout(Duration::from_secs(30)),
        )
        .unwrap();
    }
    // 文字在用量之后：观察到它即可确认用量已被产品消费，终态帧仍被阻塞。
    watcher.until(
        Instant::now() + running.remaining_timeout(Duration::from_secs(30)),
        "收到用量之后的流式文本",
        |view| {
            view.texts
                .values()
                .flatten()
                .any(|segment| segment.text == "usage-delivered")
        },
    );
    evidence
        .record_json("usage-delivered-view", &json!(&watcher.received))
        .unwrap();
    drop(watcher);
    if !deadline {
        running.interrupt().unwrap();
    }
    let outcome = send.wait_spawned(running).unwrap();
    let detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let usage_detail: Value = serde_json::from_slice(&detail.stdout).unwrap();
    assert_eq!(
        usage_detail["steps"][0]["attempts"][0]["end"]["partial_text"],
        "usage-delivered"
    );
    let stopped = send.run_command(&["daemon", "stop"]).unwrap();
    world.daemon_departed().unwrap();
    world.start_daemon().expect("显式重启后台");
    let reopened = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let result = (|| {
        if deadline {
            failed(&outcome, "deadline")?;
        } else {
            require(
                outcome.command.termination == Some(ProcessTermination::Exited(2)),
                "协作式取消的退出码应为 2",
            )?;
            require(
                outcome.command.interventions == vec![HarnessIntervention::InterruptRequested]
                    && !outcome.command.cleanup.forced
                    && outcome.command.cleanup.succeeded()
                    && outcome.command.stdout_complete
                    && outcome.command.stderr_complete,
                "应仅触发 SIGINT 干预、完整读完输出并清理干净进程组",
            )?;
            assert_accepted_and_closed(&outcome)?;
        }
        require(
            outcome.malformed_lines.is_empty() && outcome.reply_text().is_empty(),
            "不得出现畸形记录或伪造的完整回复文本",
        )?;
        let turn = final_turn(&outcome);
        require(
            turn["summary"]["outcome"] == if deadline { "failed" } else { "cancelled" }
                && turn["summary"]["notice"]["level"] == if deadline { "error" } else { "info" }
                && turn["steps"][0]["end"]["cause"]["cause"]
                    == if deadline { "deadline" } else { "cancelled" },
            "真实的超时或取消结局必须已持久化",
        )?;
        let attempts = turn["steps"][0]["attempts"].as_array().unwrap();
        require(
            attempts.len() == 1 && server.captured_requests().len() == 1,
            "应当只有一次中止尝试与一次 provider 请求",
        )?;
        require(
            attempts[0]["usage"]
                == json!({"input":1000,"cache_read":200,"cache_write":100,"output":100,"reasoning":20})
                && attempts[0]["usage_kind"] == "partial"
                && attempts[0]["cost"]["exact"] == false
                && attempts[0]["cost"]["usd"]
                    .as_f64()
                    .is_some_and(|fee| (fee - 0.0028).abs() < 1e-15),
            "中止尝试应保留已上报用量及其估算费用",
        )?;
        require(
            detail.is_clean_exit(0)
                && stopped.is_clean_exit(0)
                && reopened.is_clean_exit(0)
                && serde_json::from_slice::<Value>(&detail.stdout).unwrap()
                    == serde_json::from_slice::<Value>(&reopened.stdout).unwrap()
                && same_turn(
                    &turn,
                    &serde_json::from_slice::<Value>(&detail.stdout).unwrap(),
                ),
            "中止尝试的计量与结局在后台重开后应保持不变，且不额外发起 provider 请求",
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[
            ("查询运行中会话列表", &list),
            ("收到用量后中止的发送", &outcome.command),
            ("查询中止轮次详情", &detail),
            ("停止后台", &stopped),
            ("后台重开后查询轮次详情", &reopened),
        ],
        server.captured_requests(),
        result,
        test,
    );
}
#[cfg(feature = "fake-tools")]
#[test]
fn direct_failure_mutation_survives_provider_failure() {
    let driver = driver();
    let (world, spec) = direct_world(
        "direct-failure-mutation-survives",
        "mutation",
        "[llm.retry]\nmax_retries = 0\ninitial_delay_ms = 1\nmax_delay_ms = 1\n",
    );
    world.set_env("LATTICE_TEST_TOOLS", "write_marker");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带测试工具的后台");
    let survivor_path = world
        .project_dir()
        .join("survivor.txt")
        .display()
        .to_string();
    let create_args = serde_json::to_string(&json!({
        "action": "append_marker",
        "path": survivor_path,
        "line": "bytes\n",
    }))
    .unwrap();
    let server = wire_fake_llm(
        &world,
        "mutation",
        sequence(vec![
            tool_call("c1", "write_marker", &create_args),
            SseScript::HttpError {
                status: 500,
                body: r#"{"error":{"message":"down"}}"#.into(),
            },
        ]),
    );
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "mutation");
    let outcome = send.send("create then fail").unwrap();
    let result = (|| {
        failed(&outcome, "provider_error")?;
        let turn = final_turn(&outcome);
        require(
            turn["steps"][0]["end"]["end"] == "continue"
                && turn["steps"][0]["slots"][0]["outcome"] == "succeeded",
            "第一步工具结果已持久提交，随后第二步请求失败",
        )?;
        require(
            std::fs::read_to_string(world.project_dir().join("survivor.txt")).unwrap() == "bytes\n",
            "已写出的标记文件在后续 provider 失败后保持不变",
        )?;
        require(
            server.captured_requests().len() == 2,
            "只发出工具轮与失败轮两次请求",
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[("工具写文件后触发失败的发送", &outcome.command)],
        server.captured_requests(),
        result,
        "direct_failure_mutation_survives_provider_failure",
    );
}
#[cfg(feature = "fake-tools")]
#[test]
fn direct_failure_tool_error_projects_to_model_and_continues_next_step() {
    use lattice_system_harness::{SlotOutcome, SlotState};
    let driver = driver();
    let (world, spec) = direct_world("direct-failure-tool-error", "tool-fail", "");
    world.set_env("LATTICE_TEST_TOOLS", "check_gate");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带测试工具的后台");
    let server = wire_fake_llm(
        &world,
        "tool-fail",
        sequence(vec![
            tool_call(
                "call-fail",
                "check_gate",
                r#"{"action":"fail","code":"gate_denied","message":"simulated tool failure"}"#,
            ),
            SseScript::plain("recovered after tool error"),
        ]),
    );
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "tool-fail");
    let outcome = send.send("run failing tool then recover").unwrap();
    let detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            outcome.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let captures = server.captured_requests();
    let result = (|| {
        assert_clean_send(&outcome)?;
        assert_accepted_and_closed(&outcome)?;
        require(
            outcome.command.is_clean_exit(0)
                && outcome.has_completed()
                && outcome.reply_text() == "recovered after tool error",
            format!(
                "工具返回失败结果后仍应推进下一步并正常完成：{}",
                outcome.reply_text()
            ),
        )?;
        require(
            captures.len() == 2,
            format!("预期两次模型请求，实际为 {}", captures.len()),
        )?;
        let slots = outcome.slots();
        require(
            slots.len() == 1
                && slots[0].method == "check_gate"
                && slots[0].state == SlotState::Terminal
                && slots[0].outcome == SlotOutcome::Failed
                && slots[0].error_code.as_deref() == Some("gate_denied"),
            format!("公开槽位记录应处于失败终态且携带错误码 gate_denied：{slots:?}"),
        )?;
        let expected_wire =
            r#"{"error":{"code":"gate_denied","message":"simulated tool failure"}}"#;
        require(
            captures[1].raw["messages"][3]
                == json!({
                    "role": "tool",
                    "tool_call_id": "call-fail",
                    "content": expected_wire,
                }),
            format!(
                "第二步请求中的工具错误投影不匹配：{}",
                captures[1].raw["messages"][3]
            ),
        )?;
        require(detail.is_clean_exit(0), "查询轮次详情应返回退出码 0")?;
        let persisted: Value = serde_json::from_slice(&detail.stdout).unwrap();
        let slot = &persisted["steps"][0]["slots"][0];
        let expected_reason = json!({"kind": "failed", "value": {"code": "gate_denied"}});
        let expected_material = json!({"kind": "no_content"});
        require(
            persisted["summary"]["outcome"] == "completed"
                && persisted["steps"].as_array().unwrap().len() == 2
                && persisted["steps"][0]["end"] == json!({"end": "continue"})
                && persisted["steps"][1]["end"] == json!({"end": "finish"})
                && slot["outcome"] == "failed"
                && slot["progress"]
                    == json!({
                        "state": "terminal",
                        "outcome": "failed",
                        "reason": expected_reason,
                        "material": expected_material,
                    })
                && slot["reason"] == expected_reason
                && slot["material"] == expected_material
                && slot["binding"]["method"] == "check_gate"
                && slot["binding"]["tool_identity"] == "fake:check_gate@1"
                && same_turn(&final_turn(&outcome), &persisted),
            format!("持久化轮次详情与槽位失败结论不一致：{persisted}"),
        )
    })();
    finish_failure(
        evidence,
        &send,
        &[
            ("工具报错后恢复的轮次发送", &outcome.command),
            ("查询轮次详情", &detail),
        ],
        captures,
        result,
        "direct_failure_tool_error_projects_to_model_and_continues_next_step",
    );
}
#[test]
fn direct_failure_session_lock_rejects_busy_then_accepts_explicit_retry() {
    let driver = driver();
    let (world, spec) = direct_world("direct-failure-stale-parent", "busy", "");
    world.budget(&spec);
    world.start_daemon().expect("显式启动后台");
    let baseline_server = wire_fake_llm(&world, "busy", SseScript::plain("baseline done"));
    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "busy");
    let baseline = send.send("baseline").unwrap();
    let (gated, gate) = wire_gated_fake_llm(&world, "busy", SseScript::plain("A done"));
    let running = send.spawn("A").unwrap();
    gate.wait_until_stalled(1, running.remaining_timeout(Duration::from_secs(30)))
        .unwrap();
    let racer_server = wire_fake_llm(&world, "busy", SseScript::plain("B done"));
    let racer = send.send("B").unwrap();
    let before_retry = racer_server.captured_requests();
    gate.release(running.remaining_timeout(Duration::from_secs(2)))
        .unwrap();
    let a = send.wait_spawned(running).unwrap();
    let b = send.send("B").unwrap();
    let log = send
        .run_command(&["--json", "session", "log", send.session_id().unwrap()])
        .unwrap();
    let result = (|| {
        for outcome in [&baseline, &a, &b] {
            assert_clean_send(outcome)?;
            assert_accepted_and_closed(outcome)?;
            require(
                outcome.has_completed() && outcome.command.is_clean_exit(0),
                "已接受的轮次应正常完成",
            )?;
        }
        assert_clean_send(&racer)?;
        require(
            racer.command.is_clean_exit(1)
                && racer.accepted_turn_id().is_none()
                && rejected_kind(&racer) == Some("busy"),
            "会话忙时应直接拒绝而不接受轮次",
        )?;
        require(
            before_retry.is_empty() && racer_server.captured_requests().len() == 1,
            "会话忙拒绝绝不能排队或请求 provider",
        )?;
        let tree: Value = serde_json::from_slice(&log.stdout).unwrap();
        let rows = tree["nodes"].as_array().unwrap();
        require(
            log.is_clean_exit(0) && rows.len() == 7,
            "会话树应包含根节点与恰好三轮完整对话",
        )?;
        let previous = final_turn(&a)["steps"][0]["node"].clone();
        let b_step = rows
            .iter()
            .find(|r| r["turn_start"]["turn_id"] == b.accepted_turn_id().unwrap());
        let b_input_parent = b_step.and_then(|step| {
            let input_id = &step["node"]["parent"];
            rows.iter()
                .find(|r| &r["node"]["id"] == input_id && r["node"]["kind"]["kind"] == "input")
                .map(|input| &input["node"]["parent"])
        });
        require(
            b_input_parent == Some(&previous),
            "轮次 B 的输入节点父指针应指向轮次 A 的末节点，而非旧头节点",
        )
    })();
    let mut captures = baseline_server.captured_requests();
    captures.extend(gated.captured_requests());
    captures.extend(racer_server.captured_requests());
    finish_failure(
        evidence,
        &send,
        &[
            ("基线轮次发送", &baseline.command),
            ("并发争用触发忙拒绝", &racer.command),
            ("占用会话的轮次 A", &a.command),
            ("释放后重试轮次 B", &b.command),
            ("查询会话树", &log),
        ],
        captures,
        result,
        "direct_failure_session_lock_rejects_busy_then_accepts_explicit_retry",
    );
}

#[cfg(feature = "fake-tools")]
#[test]
fn tool_call_deadline_leaves_slot_started_and_stops_turn() {
    use lattice_system_harness::{SlotOutcome, SlotState};

    let driver = driver();
    let (world, spec) = direct_world(
        "direct-failure-tool-deadline",
        "tool-deadline",
        "[llm]\ntimeout_secs = 2\n",
    );
    world.set_env("LATTICE_TEST_TOOLS", "hold_call,write_marker");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带测试工具的后台");

    let ready_path = world.root().join("hold.ready");
    let marker_path = world.root().join("hold.marker");
    let skipped_path = world.project_dir().join("skipped.marker");
    let hold_args = serde_json::to_string(&json!({
        "action": "block",
        "ready_path": ready_path,
        "marker_path": marker_path,
        "marker_line": "hold-entered\n",
    }))
    .unwrap();
    let write_args = serde_json::to_string(&json!({
        "action": "append_marker",
        "path": skipped_path,
        "line": "must-not-run\n",
    }))
    .unwrap();

    let server = wire_fake_llm(
        &world,
        "tool-deadline",
        sequence(vec![
            SseScript::ToolCalls {
                calls: vec![
                    ("call-hold".into(), "hold_call".into(), hold_args),
                    ("call-write".into(), "write_marker".into(), write_args),
                ],
            },
            SseScript::plain("healthy after tool deadline"),
        ]),
    );

    let evidence = evidence(&world, &spec);
    let send = SessionSendDriver::new(&driver, &world, &spec, "tool-deadline");

    let outcome = send.send("block inside tool until turn deadline").unwrap();
    let requests_after_deadline = server.captured_requests();
    let first_tid = outcome.accepted_turn_id().unwrap();
    let detail = send
        .run_command(&["--json", "session", "turn", first_tid])
        .unwrap();

    let followup = send.send("follow up after deadline").unwrap();
    let followup_detail = send
        .run_command(&[
            "--json",
            "session",
            "turn",
            followup.accepted_turn_id().unwrap(),
        ])
        .unwrap();
    let detail_after = send
        .run_command(&["--json", "session", "turn", first_tid])
        .unwrap();

    let captures = server.captured_requests();
    let result = (|| {
        failed(&outcome, "deadline")?;
        require(
            requests_after_deadline.len() == 1,
            format!(
                "工具调用期超时后仅应有 1 次模型请求，实际为 {}",
                requests_after_deadline.len()
            ),
        )?;
        require(
            ready_path.exists() && marker_path.exists(),
            "hold_call 必须已进入执行并写出就绪与标记文件",
        )?;
        let ready_lines: Vec<_> = std::fs::read_to_string(&ready_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let marker_lines: Vec<_> = std::fs::read_to_string(&marker_path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        require(
            ready_lines.len() == 1
                && ready_lines[0].starts_with("hold_call:")
                && marker_lines == vec!["hold-entered"],
            format!("hold_call 只应进入一次：就绪文件={ready_lines:?}，标记文件={marker_lines:?}"),
        )?;
        require(
            !skipped_path.exists(),
            "后续槽位 write_marker 不得执行或创建目标文件",
        )?;

        let live_slots = outcome.slots();
        require(
            live_slots.len() == 2
                && live_slots[0].method == "hold_call"
                && live_slots[0].state == SlotState::Started
                && live_slots[0].outcome == SlotOutcome::Indeterminate
                && live_slots[1].method == "write_marker"
                && live_slots[1].state == SlotState::Registered
                && live_slots[1].outcome == SlotOutcome::NotExecuted,
            format!("实时槽位阶段与结局不匹配：{live_slots:?}"),
        )?;

        require(
            detail.is_clean_exit(0)
                && followup_detail.is_clean_exit(0)
                && detail_after.is_clean_exit(0),
            "轮次详情查询应全部返回退出码 0",
        )?;
        let persisted: Value = serde_json::from_slice(&detail.stdout).unwrap();
        let expected_end = json!({"end": "stop", "cause": {"cause": "deadline"}});
        require(
            persisted["summary"]["outcome"] == "failed"
                && persisted["summary"]["notice"]
                    == json!({"level": "error", "text": "turn deadline exceeded"})
                && persisted["steps"].as_array().unwrap().len() == 1
                && persisted["steps"][0]["end"] == expected_end,
            format!("持久化轮次的结局、提示或步骤结束原因不匹配：{persisted}"),
        )?;
        let slots = persisted["steps"][0]["slots"].as_array().unwrap();
        require(slots.len() == 2, format!("预期 2 个槽位：{slots:?}"))?;
        require(
            slots[0]["binding"]["method"] == "hold_call"
                && slots[0]["binding"]["tool_identity"] == "fake:hold_call@1"
                && slots[0]["progress"] == json!({"state": "started"})
                && slots[0]["outcome"] == "indeterminate"
                && slots[0]["reason"] == json!({"kind": "indeterminate", "value": "no_result"})
                && slots[0]["material"] == json!({"kind": "no_content"}),
            format!("槽位 0 应停留在已启动状态并读出未决结果：{}", slots[0]),
        )?;
        require(
            slots[1]["binding"]["method"] == "write_marker"
                && slots[1]["binding"]["tool_identity"] == "fake:write_marker@1"
                && slots[1]["progress"] == json!({"state": "registered"})
                && slots[1]["outcome"] == "not_executed"
                && slots[1]["reason"].is_null()
                && slots[1]["material"] == json!({"kind": "no_content"}),
            format!("槽位 1 应停留在已登记状态并读出未执行结果：{}", slots[1]),
        )?;
        require(
            same_turn(&final_turn(&outcome), &persisted),
            "实时条目与持久化轮次详情应一致",
        )?;

        assert_clean_send(&followup)?;
        assert_accepted_and_closed(&followup)?;
        require(
            followup.command.is_clean_exit(0)
                && followup.has_completed()
                && followup.reply_text() == "healthy after tool deadline"
                && followup.accepted_session_id() == outcome.accepted_session_id(),
            format!("同一会话后续纯文本轮应正常完成：{}", followup.summary()),
        )?;
        require(
            captures.len() == 2,
            format!(
                "后续纯文本轮完成后总模型请求数应为 2，实际为 {}",
                captures.len()
            ),
        )?;
        require(
            !skipped_path.exists()
                && std::fs::read_to_string(&marker_path).unwrap() == "hold-entered\n"
                && serde_json::from_slice::<Value>(&detail_after.stdout).unwrap() == persisted,
            "后续轮次不得重放旧工具调用或改写已收束的超时轮次",
        )
    })();

    finish_failure(
        evidence,
        &send,
        &[
            ("工具调用期超时轮次发送", &outcome.command),
            ("查询超时轮次详情", &detail),
            ("超时后发送后续轮次", &followup.command),
            ("查询后续轮次详情", &followup_detail),
            ("后续轮次后复查超时轮次详情", &detail_after),
        ],
        captures,
        result,
        "tool_call_deadline_leaves_slot_started_and_stops_turn",
    );
}

/// 同时核对人类可读输出、持久详情和公开历史条目，避免只验证前端瞬时文字。
fn check_finish_reason_reply(name: &str, reason: &str, body: &str, notice: &str, exit_code: i32) {
    let driver = driver();
    let (world, spec) = direct_world(name, "failure", "");
    let budget = world.budget(&spec);
    let server = FakeLlmServer::start_plain_http1(SseScript::Chunks {
        chunks: vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":body},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}),
            json!({"choices":[],"usage":{"prompt_tokens":271,"completion_tokens":335,"total_tokens":606}}),
        ],
    }).unwrap();
    std::fs::write(world.home().join(".lattice/providers.toml"), format!(
        "[metadata]\nauto_refresh = false\n[providers.local]\nprotocol = 'chat-completions'\nbase_url = '{}'\nauth = 'none'\n", server.base_url()
    )).unwrap();
    world.start_daemon().expect("显式启动隔离后台");
    let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
    let mut evidence = evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let human = send
            .run_command(&["session", "send", "hello", "--agent", "failure"])
            .unwrap();
        evidence.record_command("发送并读取人类可读结局", &human);
        assert!(human.is_clean_exit(exit_code), "{}", human.summary());
        assert_eq!(
            String::from_utf8_lossy(&human.stdout),
            if body.is_empty() {
                String::new()
            } else {
                format!("{body}\n")
            }
        );
        let (outcome, level) = if exit_code == 0 {
            ("completed", "warn")
        } else {
            ("failed", "error")
        };
        let stderr = String::from_utf8_lossy(&human.stderr);
        let expected_line = format!("{outcome} {level}: {notice}");
        assert_eq!(
            stderr.lines().filter(|line| *line == expected_line).count(),
            1,
            "{stderr}"
        );
        let turn_id = stderr
            .lines()
            .find_map(|line| line.strip_prefix("turn ")?.strip_suffix(": accepted"))
            .expect("应收到明确接受回执");
        let detail = send
            .run_command(&["--json", "session", "turn", turn_id])
            .unwrap();
        evidence.record_command("查询结束原因与用量", &detail);
        assert!(detail.is_clean_exit(0), "{}", detail.summary());
        let turn: Value = serde_json::from_slice(&detail.stdout).unwrap();
        assert_eq!(
            turn["summary"],
            json!({"outcome":outcome,"notice":{"level":level,"text":notice},"progress":{"progress":"closed","end":{"end":"finish"}}})
        );
        assert_eq!(turn["steps"].as_array().unwrap().len(), 1);
        assert_eq!(turn["steps"][0]["end"], json!({"end":"finish"}));
        assert_eq!(turn["steps"][0]["attempts"][0]["end"]["end"], "completed");
        assert_eq!(
            turn["steps"][0]["attempts"][0]["end"]["finish_reason"],
            json!({"kind":reason,"raw":reason})
        );
        assert_eq!(turn["usage"]["input"]["known"], 271);
        assert_eq!(turn["usage"]["output"]["known"], 335);
        let sid = turn["session_id"].as_str().unwrap();
        let mut watcher = Watcher::open(&world, budget.cap_timeout(spec.step_timeout()), sid);
        let entries = watcher.initial().raw_entries();
        evidence
            .record_json("持久历史条目", &json!(entries))
            .unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry["kind"] == "step")
            .expect("历史应保留结束步骤");
        assert_eq!(entry["step"], turn["steps"][0]);
        assert_eq!(entry["summary"], turn["summary"]);
        let saved_text: String = entry["reply"]["assistant"]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["semantic"]["text"]["text"].as_str())
            .collect();
        assert_eq!(saved_text, body, "异常完成也应保留全部已生成正文");
        assert_eq!(
            server.captured_requests().len(),
            1,
            "异常结束原因不触发自动重试"
        );
        record_session(
            &send,
            &mut evidence,
            sid,
            json!({"finish_reason":reason,"exit_code":exit_code}),
        );
    }));
    evidence.record_captures(server.captured_requests());
    finish_recorded(evidence, result);
}

#[test]
fn direct_failure_plain_http1_initial_empty_stop_reply_commits_failed_error() {
    check_finish_reason_reply("finish-empty-stop", "stop", "", "模型未返回任何内容", 1);
}

#[test]
fn direct_failure_length_with_text_completes_with_warn_exit_zero() {
    check_finish_reason_reply(
        "finish-length",
        "length",
        "半截输出正文",
        "模型达到输出上限，回复已截断",
        0,
    );
}

#[test]
fn direct_failure_content_filter_with_partial_text_fails_preserving_reply() {
    check_finish_reason_reply(
        "finish-content-filter",
        "content_filter",
        "过滤前半截正文",
        "模型回复已被内容过滤拦截",
        1,
    );
}

#[cfg(feature = "fake-tools")]
#[test]
fn empty_stop_reply_after_tool_call_completes_cleanly_without_notice() {
    let driver = driver();
    let (world, spec) = direct_world("finish-empty-after-tool", "failure", "");
    world.set_env("LATTICE_TEST_TOOLS", "read_note");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带假工具的隔离后台");
    let server = wire_fake_llm(
        &world,
        "failure",
        sequence(vec![
            tool_call(
                "call-1",
                "read_note",
                r#"{"action":"read","value":{"ok":true}}"#,
            ),
            SseScript::Chunks {
                chunks: vec![json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})],
            },
        ]),
    );
    let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
    let mut evidence = evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sent = send.send("read a note").unwrap();
        evidence.record_command("工具调用后空回复", &sent.command);
        assert_clean_send(&sent).unwrap();
        assert_accepted_and_closed(&sent).unwrap();
        assert!(sent.command.is_clean_exit(0), "{}", sent.summary());
        let detail = send
            .run_command(&[
                "--json",
                "session",
                "turn",
                sent.accepted_turn_id().unwrap(),
            ])
            .unwrap();
        evidence.record_command("查询工具后空回复的持久结局", &detail);
        assert!(detail.is_clean_exit(0));
        let turn: Value = serde_json::from_slice(&detail.stdout).unwrap();
        assert!(same_turn(&live_turn(&sent), &turn));
        assert_eq!(turn["steps"].as_array().unwrap().len(), 2);
        assert_eq!(turn["steps"][0]["end"], json!({"end":"continue"}));
        assert_eq!(turn["steps"][0]["slots"].as_array().unwrap().len(), 1);
        assert_eq!(turn["steps"][1]["end"], json!({"end":"finish"}));
        assert_eq!(
            turn["steps"][1]["attempts"][0]["end"]["finish_reason"],
            json!({"kind":"stop","raw":"stop"})
        );
        assert_eq!(turn["summary"]["outcome"], "completed");
        assert!(turn["summary"]["notice"].is_null());
        assert_eq!(server.captured_requests().len(), 2);
        record_session(
            &send,
            &mut evidence,
            sent.accepted_session_id().unwrap(),
            json!({"steps":2,"finish_reason":"stop"}),
        );
    }));
    evidence.record_captures(server.captured_requests());
    finish_recorded(evidence, result);
}

#[test]
fn direct_failure_unconsumed_stream_text_survives_in_stopped_attempt_across_views() {
    for cancel in [false, true] {
        stopped_partial_across_views(true, cancel);
    }
}

fn stopped_partial_across_views(slow: bool, cancel: bool) {
    use lattice_system_harness::{AttemptState, LatticeCommand, SegmentKind};
    let driver = driver();
    let (world, spec) = direct_world(
        if slow {
            if cancel {
                "unconsumed-partial-cancel"
            } else {
                "unconsumed-partial-failure"
            }
        } else {
            "disconnect-partial-live"
        },
        "failure",
        "[llm.retry]\nmax_retries = 0\n",
    );
    let budget = world.budget(&spec);
    let timeout = || budget.cap_timeout(spec.step_timeout());
    world.start_daemon().unwrap();
    let partial = if slow {
        "unconsumed-partial"
    } else {
        "partial"
    };
    let delta = if slow {
        json!({"reasoning_content":"hidden-thinking","content":partial,"tool_calls":[{"index":0,"id":"broken-call","type":"function","function":{"name":"broken_tool","arguments":"{\"path\":\"half"}}]})
    } else {
        json!({"content":partial})
    };
    let (server, gate) = FakeLlmServer::start_segmented(
        SseScript::NativeEvents {
            events: vec![
                (None, json!({"choices":[{"index":0,"delta":delta}]})),
                (None, json!({"choices":[]})),
            ],
        },
        timeout(),
    )
    .unwrap();
    world
        .wire_provider(
            ProviderFixture::chat_completions("failure"),
            &server,
            FAKE_API_KEY,
        )
        .unwrap();
    let sid = "11111111111141118111111111111111";
    let configured = ipc(
        &world,
        timeout(),
        configure_request(&world, json!({"new":sid}), Some("failure"), None, None),
    );
    assert_eq!(configured["response"], "configure", "{configured}");
    let mut evidence = evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut unread = Watcher::open(&world, timeout(), sid);
        unread.initial();
        let mut running = driver
            .start(
                &world,
                &LatticeCommand {
                    args: vec![
                        "session".into(),
                        "send".into(),
                        "trigger partial".into(),
                        "--session".into(),
                        sid.into(),
                    ],
                    timeout: Some(timeout()),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, timeout()).unwrap();
        let mut live = Watcher::open(&world, timeout(), sid);
        live.initial();
        gate.release_next(timeout()).unwrap();
        gate.wait_until_stalled(2, timeout()).unwrap();
        live.until(
            Instant::now() + timeout(),
            "后台已消费部分正文",
            |view| {
                view.texts
                    .values()
                    .flatten()
                    .any(|segment| segment.kind == SegmentKind::Text && segment.text == partial)
            },
        );
        if cancel {
            running.interrupt().unwrap();
        } else {
            gate.release_next(timeout()).unwrap();
        }
        let outcome = running.wait(None).unwrap();
        evidence.record_command("实时人类输出", &outcome);
        assert_eq!(
            outcome.exit_code(),
            Some(if cancel { 2 } else { 1 }),
            "{}",
            outcome.summary()
        );
        assert_eq!(
            outcome.interventions,
            if cancel {
                vec![HarnessIntervention::InterruptRequested]
            } else {
                vec![]
            }
        );
        assert_eq!(
            String::from_utf8_lossy(&outcome.stdout),
            format!("{partial}\n")
        );
        let notice = "提示：第 1 次请求已中断，回复不完整";
        assert_eq!(
            String::from_utf8_lossy(&outcome.stderr)
                .lines()
                .filter(|line| *line == notice)
                .count(),
            1
        );
        let closed = |view: &lattice_system_harness::ViewState| {
            view.entries
                .values()
                .any(|entry| entry.step().is_some_and(|step| step.progress.is_closed()))
        };
        live.until(Instant::now() + timeout(), "实时停止条目", closed);
        unread.until(
            Instant::now() + timeout(),
            "暂停读取后排空到持久条目",
            closed,
        );
        let streamed: String = unread
            .view
            .texts
            .values()
            .flatten()
            .filter(|segment| segment.kind == SegmentKind::Text)
            .map(|segment| segment.text.as_str())
            .collect();
        assert!(
            partial.starts_with(&streamed),
            "慢观察者只允许收到正文前缀：{streamed}"
        );
        let check = |view: &lattice_system_harness::ViewState| {
            let entry = view
                .entries
                .values()
                .find(|entry| entry.step().is_some())
                .unwrap();
            assert_eq!(
                entry.raw["step"]["attempts"][0]["end"]["partial_text"],
                partial
            );
            assert!(
                matches!(&entry.step().unwrap().attempts[0], AttemptState::EndedStopped { partial_text:Some(text) } if text == partial)
            );
            assert!(entry.raw["reply"].is_null());
            assert!(entry.raw["step"]["slots"].as_array().unwrap().is_empty());
            assert!(!entry.raw.to_string().contains("hidden-thinking"));
            assert!(!entry.raw.to_string().contains("broken_tool"));
            entry.turn_id.clone().unwrap()
        };
        let tid = check(&unread.view);
        check(&live.view);
        drop(unread);
        drop(live);
        let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
        for reopen in [false, true] {
            if reopen {
                world.restart_daemon().unwrap();
            }
            let mut post_stop = Watcher::open(&world, timeout(), sid);
            post_stop.initial();
            assert!(post_stop.view.texts.is_empty());
            assert_eq!(check(&post_stop.view), tid);
            let json_follow = send
                .run_command(&["--json", "session", "turn", &tid, "--follow"])
                .unwrap();
            evidence.record_command(format!("零文本 JSON 跟随 reopen={reopen}"), &json_follow);
            assert!(json_follow.is_clean_exit(if cancel { 2 } else { 1 }));
            let records = String::from_utf8_lossy(&json_follow.stdout)
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert!(records.iter().all(|record| record["type"] != "text"));
            assert!(records.iter().any(|record| record["type"] == "entry"
                && record["step"]["attempts"][0]["end"]["partial_text"] == partial));
            let follow = send
                .run_command(&["session", "turn", &tid, "--follow"])
                .unwrap();
            evidence.record_command(format!("人类跟随 reopen={reopen}"), &follow);
            assert!(follow.is_clean_exit(if cancel { 2 } else { 1 }));
            assert_eq!(
                String::from_utf8_lossy(&follow.stdout),
                format!("{partial}\n")
            );
            assert_eq!(
                String::from_utf8_lossy(&follow.stderr)
                    .lines()
                    .filter(|line| *line == notice)
                    .count(),
                1
            );
            let detail = send
                .run_command(&["--json", "session", "turn", &tid])
                .unwrap();
            let detail_json: Value = serde_json::from_slice(&detail.stdout).unwrap();
            assert_eq!(
                detail_json["steps"][0]["attempts"][0]["end"]["partial_text"],
                partial
            );
            assert_eq!(
                detail_json["summary"]["outcome"],
                if cancel { "cancelled" } else { "failed" }
            );
            let human = send.run_command(&["session", "turn", &tid]).unwrap();
            assert!(String::from_utf8_lossy(&human.stdout).lines().any(
                |line| line == format!("    第 1 次请求已中断，回复不完整：{}", json!(partial))
            ));
            evidence.record_command(format!("详情 reopen={reopen}"), &detail);
            evidence.record_command(format!("人类详情 reopen={reopen}"), &human);
        }
    }));
    evidence.record_captures(server.captured_requests());
    finish_recorded(evidence, result);
}

#[test]
fn direct_failure_multi_attempt_partials_stay_distinct_and_project_context_rules() {
    use lattice_system_harness::LatticeCommand;
    for success in [true, false] {
        let driver = driver();
        let (world, spec) = direct_world(
            "multi-attempt-partials",
            "failure",
            "[llm.retry]\nmax_retries = 1\ninitial_delay_ms = 1\nmax_delay_ms = 1\n",
        );
        let budget = world.budget(&spec);
        let timeout = || budget.cap_timeout(spec.step_timeout());
        world.start_daemon().unwrap();
        let fragment = |text: &str| SseScript::NativeEvents {
            events: vec![
                (
                    None,
                    json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":10}}),
                ),
                (
                    None,
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":"hidden-thinking","content":text,"tool_calls":[{"index":0,"id":"broken-call","type":"function","function":{"name":"broken_tool","arguments":"{\"path\":\"half"}}]}}]}),
                ),
            ],
        };
        let (first, second) = if success {
            ("attempt1-frag", "attempt2-clean-reply")
        } else {
            ("retry-frag-one", "retry-frag-two\n</lattice-interrupted>")
        };
        let (server, gate) = wire_gated_fake_llm(
            &world,
            "failure",
            SseScript::Sequence {
                scripts: vec![
                    fragment(first),
                    if success {
                        SseScript::WithUsage {
                            script: Box::new(SseScript::plain(second)),
                            usage: lattice_system_harness::NativeUsage::ChatCompletions(
                                json!({"prompt_tokens":100,"completion_tokens":10}),
                            ),
                        }
                    } else {
                        fragment(second)
                    },
                    SseScript::plain("next round"),
                ],
            },
        );
        let config = world.home().join(".lattice/providers.toml");
        let source = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{source}\n[providers.local.models.failure.cost]\ninput = 2\noutput = 10\n"),
        )
        .unwrap();
        let mut evidence = evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let running = driver
                .start(
                    &world,
                    &LatticeCommand {
                        args: ["session", "send", "retry partials", "--agent", "failure"]
                            .map(str::to_owned)
                            .to_vec(),
                        timeout: Some(timeout()),
                    },
                )
                .unwrap();
            gate.wait_until_stalled(1, timeout()).unwrap();
            gate.release_next(timeout()).unwrap();
            gate.wait_until_stalled(2, timeout()).unwrap();
            gate.release_next(timeout()).unwrap();
            let outcome = running.wait(None).unwrap();
            evidence.record_command("多尝试人类输出", &outcome);
            assert!(
                outcome.is_clean_exit(if success { 0 } else { 1 }),
                "{}",
                outcome.summary()
            );
            assert_eq!(
                String::from_utf8_lossy(&outcome.stdout),
                format!("{first}\n\n{second}\n")
            );
            let stderr = String::from_utf8_lossy(&outcome.stderr);
            let notices = stderr
                .lines()
                .filter(|line| line.starts_with("提示：第 "))
                .collect::<Vec<_>>();
            assert_eq!(
                notices,
                if success {
                    vec!["提示：第 1 次请求已中断，回复不完整"]
                } else {
                    vec![
                        "提示：第 1 次请求已中断，回复不完整",
                        "提示：第 2 次请求已中断，回复不完整",
                    ]
                }
            );
            let send = SessionSendDriver::new(&driver, &world, &spec, "failure");
            let listed = send.run_command(&["--json", "session", "list"]).unwrap();
            let sessions: Value = serde_json::from_slice(&listed.stdout).unwrap();
            let sid = sessions[0]["session_id"].as_str().unwrap();
            let mut watcher = Watcher::open(&world, timeout(), sid);
            watcher.initial();
            let entry = watcher
                .view
                .entries
                .values()
                .find(|entry| entry.step().is_some())
                .unwrap();
            let tid = entry.turn_id.as_deref().unwrap();
            let detail = send
                .run_command(&["--json", "session", "turn", tid])
                .unwrap();
            evidence.record_command("多尝试持久详情", &detail);
            let detail: Value = serde_json::from_slice(&detail.stdout).unwrap();
            let attempts = detail["steps"][0]["attempts"].as_array().unwrap();
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0]["end"]["partial_text"], first);
            assert!(
                attempts[0]["end"]["diagnostic"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            );
            if success {
                assert_eq!(attempts[1]["end"]["end"], "completed");
            } else {
                assert_eq!(attempts[1]["end"]["partial_text"], second);
                assert!(
                    attempts[1]["end"]["diagnostic"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
                );
            }
            for attempt in attempts {
                assert_eq!(attempt["usage"]["input"], 100);
                assert_eq!(attempt["usage"]["output"], 10);
                assert!((attempt["cost"]["usd"].as_f64().unwrap() - 0.0003).abs() < 1e-12);
            }
            assert_eq!(detail["usage"]["input"]["known"], 200);
            assert_eq!(detail["usage"]["output"]["known"], 20);
            assert!(
                (detail["usage"]["cost"]["known"]["usd"].as_f64().unwrap() - 0.0006).abs() < 1e-12
            );
            let next = driver
                .start(
                    &world,
                    &LatticeCommand {
                        args: ["session", "send", "continue", "--session", sid]
                            .map(str::to_owned)
                            .to_vec(),
                        timeout: Some(timeout()),
                    },
                )
                .unwrap();
            gate.wait_until_stalled(3, timeout()).unwrap();
            let captures = server.captured_requests();
            let messages = captures[2].raw["messages"].as_array().unwrap();
            let assistant = messages
                .iter()
                .find(|message| message["role"] == "assistant")
                .unwrap();
            let context = assistant["content"].as_str().unwrap();
            if success {
                assert_eq!(context, second);
                assert!(!context.contains("<lattice-interrupted"));
            } else {
                assert!(context.starts_with("retry-frag-two\n\\</lattice-interrupted>\n<lattice-interrupted cause=\"provider_error\">"));
                assert!(context.ends_with("</lattice-interrupted>"));
            }
            assert!(!captures[2].raw.to_string().contains(first));
            assert!(!captures[2].raw.to_string().contains("hidden-thinking"));
            assert!(
                messages
                    .iter()
                    .all(|message| message.get("tool_calls").is_none())
            );
            gate.release_next(timeout()).unwrap();
            let next = next.wait(None).unwrap();
            assert!(next.is_clean_exit(0), "{}", next.summary());
            evidence.record_command("跨轮上下文请求", &next);
        }));
        evidence.record_captures(server.captured_requests());
        finish_recorded(evidence, result);
    }
}
