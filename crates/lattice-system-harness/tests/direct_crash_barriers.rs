// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 真实后台在 Turn 推进的各会话库提交点崩溃后，重开不经写入即可读到确定结局：接受回执、
//! 取消、会话设置、分叉与槽位收尾在崩溃前后一致，随后的 `send` 与 `rewind` 直接进行。
//!
//! 场景在真实后台提交后发送 `SIGSTOP` 与 `SIGKILL`；只经 CLI 与公开 IPC 读取会话事实。
mod support;

use lattice_system_harness::{
    CommandOutcome, FAKE_API_KEY, FakeLlmServer, LatticeCommand, ScenarioEvidence, ScenarioSpec,
    ScenarioWorld, Segment, SegmentKind, SseScript, StepEnd, StepProgress, ViewState,
    merge_segments,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use support::{
    Watcher, Wire, configure_request, ipc, parse_send_stdout, submit_request, turn_closed,
    turn_lookup,
};

/// 直接经 IPC 提交时由测试充当客户端生成的身份。
const TURN: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";
const THIRD: &str = "00000000-0000-4000-8000-000000000003";
const SESSION: &str = "5e550000000000000000000000000001";
const BARRIER: &str = "LATTICE_TEST_TURN_BARRIER";
const ACK: &str = "LATTICE_TEST_TURN_BARRIER_ACK";
const TEST_TOOLS: &str = "LATTICE_TEST_TOOLS";

fn timeout(world: &ScenarioWorld, spec: &ScenarioSpec) -> Duration {
    world.budget(spec).cap_timeout(spec.step_timeout())
}
/// 一段观察等待的绝对截止时间。
fn deadline(world: &ScenarioWorld, spec: &ScenarioSpec) -> Instant {
    Instant::now() + timeout(world, spec)
}
/// 新开一次 `watch` 并读完开头的会话头与最近几轮。
fn watch(world: &ScenarioWorld, spec: &ScenarioSpec, sid: &str) -> Watcher {
    let mut watcher = Watcher::open(world, timeout(world, spec), sid);
    watcher.initial();
    watcher
}
/// 按轮次标识查询已接受的一轮，返回轮次详情 JSON。
fn accepted_detail(world: &ScenarioWorld, spec: &ScenarioSpec, tid: &str) -> Value {
    let response = turn_lookup(world, timeout(world, spec), tid);
    assert_eq!(response["response"], "turn", "{response}");
    assert_eq!(response["value"]["status"], "accepted", "{response}");
    response["value"]["turn"].clone()
}
fn cancel(world: &ScenarioWorld, spec: &ScenarioSpec, tid: &str) -> Value {
    ipc(
        world,
        timeout(world, spec),
        json!({"operation":"cancel","turn_id":tid}),
    )
}
/// CLI 生成的身份：从会话列表中唯一一个未关闭的最后一轮读出。
fn running_turn(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
) -> (String, String) {
    let list = read_json(world, spec, evidence, &["--json", "session", "list"]);
    let running: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| {
            Some((
                row["session_id"].as_str()?.to_owned(),
                row["unclosed_turn"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(running.len(), 1, "{list}");
    running.into_iter().next().unwrap()
}
/// 已知会话中未关闭的最后一轮。
fn unclosed_turn(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
    sid: &str,
) -> String {
    read_json(world, spec, evidence, &["--json", "session", "log", sid])["unclosed_turn"]
        .as_str()
        .expect("应有未收束轮次标识")
        .to_owned()
}
/// 观察者持有的某个步骤条目的进度。
fn step_progress(view: &ViewState, node: u64) -> Option<&StepProgress> {
    view.entries
        .get(&node)
        .and_then(|entry| entry.step())
        .map(|step| &step.progress)
}
fn segment(kind: SegmentKind, text: &str) -> Segment {
    Segment {
        kind,
        text: text.into(),
    }
}
fn cli(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
    args: &[&str],
    code: i32,
) -> CommandOutcome {
    let result = support::driver()
        .run(
            world,
            &LatticeCommand {
                args: args.iter().map(|v| (*v).into()).collect(),
                timeout: Some(world.budget(spec).cap_timeout(spec.step_timeout())),
            },
        )
        .unwrap();
    evidence.record_command(format!("执行命令（{}）", args.join(" ")), &result);
    assert!(
        result.is_clean_exit(code),
        "{}: {}",
        args.join(" "),
        result.summary()
    );
    result
}
fn read_json(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
    args: &[&str],
) -> Value {
    serde_json::from_slice(&cli(world, spec, evidence, args, 0).stdout).unwrap()
}
fn wait_for_ack(path: &Path, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(value) = serde_json::from_slice(&bytes)
        {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "未在截止时间前等到崩溃屏障确认文件"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// 等待假工具在进入 `execute` 时写出完整的就绪标记行。
fn wait_for_ready(path: &Path, timeout: Duration) {
    let until = Instant::now() + timeout;
    loop {
        if std::fs::read_to_string(path).is_ok_and(|content| content.ends_with('\n')) {
            return;
        }
        assert!(
            Instant::now() < until,
            "假工具未在预算内写入就绪文件 {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// 读取假工具追加的标记文件行列表，文件不存在时返回空列表。
fn marker_lines(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(content) => content.lines().map(str::to_owned).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("读取假工具标记文件 {} 失败：{error}", path.display()),
    }
}
fn chunk(delta: Value) -> Value {
    json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})
}
fn calls(prefix: &str, write_path: &Path, calls_log: &Path) -> Value {
    let read_args = |tag: &str| {
        json!({
            "action": "read",
            "marker_path": calls_log,
            "marker_line": format!("{prefix}-{tag}\n"),
        })
        .to_string()
    };
    let write_args = json!({
        "action": "append_marker",
        "path": write_path,
        "line": "durable\n",
    })
    .to_string();
    json!({"tool_calls":[
        {"index":0,"id":format!("{prefix}-read"),"type":"function","function":{"name":"read_note","arguments":read_args("read")}},
        {"index":1,"id":format!("{prefix}-write"),"type":"function","function":{"name":"write_marker","arguments":write_args}},
        {"index":2,"id":format!("{prefix}-tail"),"type":"function","function":{"name":"read_note","arguments":read_args("tail")}}
    ]})
}
fn end() -> Value {
    json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}
fn provenance(world: &ScenarioWorld, evidence: &mut ScenarioEvidence, script: Value) {
    let driver = support::driver();
    let daemon_driver = support::daemon_driver();
    let bytes = std::fs::read(driver.binary_path()).unwrap();
    let daemon_bytes = std::fs::read(daemon_driver.binary_path()).unwrap();
    let test = script["test"]
        .as_str()
        .expect("provenance 需携带精确测试名称");
    evidence.record_json("provenance", &json!({
        "binary":driver.binary_path(),"binary_blake3":blake3::hash(&bytes).to_hex().to_string(),
        "daemon_binary":daemon_driver.binary_path(),"daemon_binary_blake3":blake3::hash(&daemon_bytes).to_hex().to_string(),
        "features":"lattice-server/test-fake-tools,lattice-server/test-crash-barriers","harness_features":"fake-tools,crash-barriers","profile":"debug",
        "state_root":world.session_store_dir().parent(),"script":script,
        "reproduce":format!("CARGO_BUILD_JOBS=8 cargo build -p lattice-cli --bin lattice && CARGO_BUILD_JOBS=8 cargo build -p lattice-daemon --bin lattice-daemon --features lattice-server/test-fake-tools,lattice-server/test-crash-barriers && TMPDIR=/tmp LATTICE_BIN=$(pwd)/target/debug/lattice LATTICE_DAEMON_BIN=$(pwd)/target/debug/lattice-daemon CARGO_BUILD_JOBS=8 cargo test -p lattice-system-harness --features fake-tools,crash-barriers --test direct_crash_barriers {test} -- --exact --nocapture")
    })).unwrap();
}
fn stage(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
    sid: &str,
    tid: &str,
) -> Value {
    read_json(world, spec, evidence, &["--json", "session", "list"]);
    read_json(world, spec, evidence, &["--json", "session", "log", sid]);
    cli(world, spec, evidence, &["session", "log", sid], 0);
    read_json(world, spec, evidence, &["--json", "session", "turn", tid])
}

#[test]
fn cross_project_operator_lifecycle_cursor_and_payload_isolation() {
    use lattice_system_harness::{RunningCommand, SessionSendDriver};
    use std::collections::BTreeSet;
    let (world, spec) = support::direct_world("operator-global-matrix", "operator", "");
    world.set_env(TEST_TOOLS, "record_item,hold_call");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let profile = world
            .project_dir()
            .join(".lattice/agents/operator/agent.toml");
        let beta = world.root().join("beta");
        std::fs::create_dir_all(beta.join(".lattice/agents/operator")).unwrap();
        std::fs::copy(&profile, beta.join(".lattice/agents/operator/agent.toml")).unwrap();
        gix::init(&beta).unwrap();
        let alpha_log = world.root().join("alpha-small.marker");
        let beta_marker = world.root().join("beta.marker");
        let never_marker = world.root().join("never.marker");
        let mut batch = (0..19)
            .map(|i| {
                (
                    format!("small-{i}"),
                    "record_item".into(),
                    json!({
                        "action": "read",
                        "marker_path": alpha_log,
                        "marker_line": format!("small-{i}\n"),
                        "note": format!("private-small-{i}"),
                        "value": {"secret": format!("private-result-{i}")},
                    })
                    .to_string(),
                )
            })
            .collect::<Vec<_>>();
        batch.extend([
            (
                "large".into(),
                "record_item".into(),
                json!({
                    "action": "oversize",
                    "note": "private-large-".repeat(6000),
                })
                .to_string(),
            ),
            (
                "transient-fail".into(),
                "record_item".into(),
                json!({
                    "action": "fail",
                    "code": "execution_failed",
                    "message": "private-error-detail",
                })
                .to_string(),
            ),
            (
                "type-fail".into(),
                "record_item".into(),
                json!({
                    "action": "fail",
                    "code": "type_error",
                    "message": "absent-private.txt",
                })
                .to_string(),
            ),
        ]);
        let waiting_script = |crash: bool| SseScript::ToolCalls {
            calls: vec![
                (
                    "hold".into(),
                    "hold_call".into(),
                    json!({
                        "action": "block",
                        "ready_path": world.root().join(format!("hold-{crash}.ready")),
                        "marker_path": world.root().join(format!("hold-{crash}.marker")),
                        "marker_line": format!("hold-{crash}\n"),
                    })
                    .to_string(),
                ),
                (
                    "tail".into(),
                    "record_item".into(),
                    json!({
                        "action": "append_marker",
                        "path": never_marker,
                        "line": "never-private\n",
                    })
                    .to_string(),
                ),
            ],
        };
        let script = support::sequence(vec![
            SseScript::ToolCalls { calls: batch },
            SseScript::plain("matrix complete"),
            waiting_script(false),
            waiting_script(true),
        ]);
        provenance(
            &world,
            &mut evidence,
            json!({
                "test": "cross_project_operator_lifecycle_cursor_and_payload_isolation",
                "script": format!("{script:?}"),
                "projects": 2,
                "first_calls": 22,
                "sync": "fake tool block + ready_path for cancellation or SIGKILL",
            }),
        );
        let mut daemon_pgid = Some(support::crash::start(&world, &spec, &budget));
        let mut provider = support::wire_fake_llm(&world, "operator", script);
        let driver = support::driver();
        let send = SessionSendDriver::new(&driver, &world, &spec, "operator");
        let first = send.send("all determinate outcomes").unwrap();
        evidence.record_command("alpha 项目确定性工具轮次发送", &first.command);
        support::assert_clean_send(&first).unwrap();
        assert!(first.command.is_clean_exit(0));
        let sid = send.session_id().unwrap();
        let tid = first.accepted_turn_id().unwrap();
        let initial = stage(&world, &spec, &mut evidence, sid, tid);
        let slots = initial["steps"][0]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 22);
        for slot in &slots[..19] {
            assert_eq!(slot["outcome"], "succeeded");
            assert_eq!(slot["material"]["kind"], "available");
        }
        assert_eq!(slots[19]["outcome"], "succeeded");
        assert_eq!(slots[19]["material"]["kind"], "output_too_large");
        assert!(slots[19]["material"]["byte_length"].as_u64().unwrap() > 65536);
        assert_eq!(slots[20]["outcome"], "failed");
        assert_eq!(
            slots[20]["reason"],
            json!({"kind":"failed","value":{"code":"execution_failed"}})
        );
        assert_eq!(slots[20]["material"], json!({"kind":"no_content"}));
        assert_eq!(slots[21]["outcome"], "failed");
        assert_eq!(
            slots[21]["reason"],
            json!({"kind":"failed","value":{"code":"type_error"}})
        );
        assert_eq!(slots[21]["material"], json!({"kind":"no_content"}));

        let mut beta_provider = FakeLlmServer::start(support::sequence(vec![
            support::tool_call(
                "beta",
                "record_item",
                &json!({
                    "action": "append_marker",
                    "path": beta_marker,
                    "line": "beta-line\n",
                    "note": "beta-private",
                })
                .to_string(),
            ),
            SseScript::plain("beta complete"),
        ]))
        .unwrap();
        world
            .wire_provider(
                lattice_system_harness::ProviderFixture::chat_completions("operator"),
                &beta_provider,
                FAKE_API_KEY,
            )
            .unwrap();
        let beta_read = |args: &[&str], evidence: &mut ScenarioEvidence| {
            let mut cmd = world.command(driver.binary_path());
            cmd.current_dir(&beta).args(args);
            let out = RunningCommand::spawn(cmd)
                .unwrap()
                .wait(Some(budget.cap_timeout(spec.step_timeout())))
                .unwrap();
            evidence.record_command(format!("beta 项目执行命令（{}）", args.join(" ")), &out);
            assert!(out.is_clean_exit(0), "{}", out.summary());
            out
        };
        let second = beta_read(
            &[
                "--json",
                "session",
                "send",
                "beta input",
                "--agent",
                "operator",
            ],
            &mut evidence,
        );
        let second = parse_send_stdout(&second.stdout, second.exit_code());
        assert!(second.malformed_lines.is_empty());
        let beta_tid = second.accepted_turn_id().unwrap().to_owned();
        assert_eq!(world.daemon_pids().unwrap().len(), 1);
        let beta_turn: Value = serde_json::from_slice(
            &beta_read(&["--json", "session", "turn", &beta_tid], &mut evidence).stdout,
        )
        .unwrap();
        let beta_sid = beta_turn["session_id"].as_str().unwrap().to_owned();
        assert_ne!(beta_sid, sid);
        let sessions = read_json(&world, &spec, &mut evidence, &["--json", "session", "list"]);
        let paths: BTreeSet<Vec<u8>> = sessions
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                row["project_path"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|byte| u8::try_from(byte.as_u64().unwrap()).unwrap())
                    .collect()
            })
            .collect();
        let expected_paths = BTreeSet::from([
            support::path_bytes(&world.project_dir().canonicalize().unwrap()).to_vec(),
            support::path_bytes(&beta.canonicalize().unwrap()).to_vec(),
        ]);
        assert_eq!(
            paths, expected_paths,
            "两个项目在共享后台中各自绑定各自的规范项目路径"
        );
        // 跨项目写操作（在 alpha 工作区对 beta 会话执行 `rewind`）被项目绑定检查拒绝。
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", &beta_sid, "0"],
            2,
        );

        world
            .wire_provider(
                lattice_system_harness::ProviderFixture::chat_completions("operator"),
                &provider,
                FAKE_API_KEY,
            )
            .unwrap();
        let mut turns = vec![tid.to_string()];
        let mut windows = Vec::new();
        for crash in [false, true] {
            let ready_path = world.root().join(format!("hold-{crash}.ready"));
            let hold_marker = world.root().join(format!("hold-{crash}.marker"));
            let front = driver
                .start(
                    &world,
                    &LatticeCommand {
                        args: ["--json", "session", "send", "wait hold", "--session", sid]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                        timeout: Some(budget.cap_timeout(spec.step_timeout())),
                    },
                )
                .unwrap();
            wait_for_ready(&ready_path, budget.cap_timeout(spec.step_timeout()));
            let turn = unclosed_turn(&world, &spec, &mut evidence, sid);
            let active = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", &turn],
            );
            assert_eq!(active["steps"][0]["progress"]["progress"], "executing");
            assert_eq!(
                active["steps"][0]["slots"][0]["progress"]["state"],
                "started"
            );
            assert_eq!(active["steps"][0]["slots"][0]["outcome"], "indeterminate");
            assert_eq!(
                active["steps"][0]["slots"][0]["reason"],
                json!({"kind":"indeterminate","value":"no_result"})
            );
            assert_eq!(
                active["steps"][0]["slots"][1]["progress"]["state"],
                "registered"
            );
            assert_eq!(active["steps"][0]["slots"][1]["outcome"], "not_executed");
            let count = provider.captured_requests().len();
            if crash {
                let owned_pgid = daemon_pgid.take().unwrap();
                assert_eq!(world.daemon_pids().unwrap(), vec![owned_pgid]);
                evidence
                    .record_json(
                        "crash-processes",
                        &json!({
                            "backend_pgid": owned_pgid,
                            "frontend_pgid": front.pgid(),
                            "cut": "fake block ready_path written, Started durable",
                            "state_root": world.session_store_dir().parent(),
                        }),
                    )
                    .unwrap();
                assert_ne!(owned_pgid, front.pgid());
                let killed = world.kill_daemon().expect("强制终止活跃工具期间的自有后台");
                evidence.record_command("活跃工具执行期间向后台发送 SIGKILL", &killed);
                support::assert_forced_kill(&killed);
                assert!(world.daemon_pids().unwrap().is_empty());
                let out = front.wait(None).unwrap();
                evidence.record_command("前端观察到工具执行期间后台崩溃", &out);
                assert!(out.is_clean_exit(1));
                world.start_daemon().expect("崩溃后显式重启后台");
                let orphan = stage(&world, &spec, &mut evidence, sid, &turn);
                assert_eq!(orphan["summary"]["outcome"], "failed");
                assert_eq!(
                    orphan["steps"][0]["slots"][0]["progress"]["state"],
                    "started"
                );
                let head = read_json(
                    &world,
                    &spec,
                    &mut evidence,
                    &["--json", "session", "log", sid],
                )["session"]["current"]
                    .as_u64()
                    .unwrap()
                    .to_string();
                read_json(
                    &world,
                    &spec,
                    &mut evidence,
                    &["--json", "session", "rewind", sid, &head],
                );
            } else {
                assert_eq!(cancel(&world, &spec, &turn)["value"]["owned"], true);
                let out = front.wait(None).unwrap();
                evidence.record_command("取消工具执行期间的发送", &out);
                assert!(out.is_clean_exit(2));
            }
            let closed = stage(&world, &spec, &mut evidence, sid, &turn);
            // 已进入启动态的调用没有确定结果：崩溃时是未取得结果，取消时是执行器返回的已取消。
            assert_eq!(closed["steps"][0]["slots"][0]["outcome"], "indeterminate");
            assert_eq!(
                closed["steps"][0]["slots"][0]["reason"],
                json!({"kind":"indeterminate","value":if crash { "no_result" } else { "cancelled" }})
            );
            assert_eq!(
                closed["steps"][0]["end"]["cause"]["cause"],
                if crash { "process_exit" } else { "cancelled" }
            );
            assert!(closed["steps"][0]["slots"][1]["reason"].is_null());
            assert_eq!(closed["steps"][0]["slots"][1]["outcome"], "not_executed");
            assert_eq!(
                marker_lines(&hold_marker),
                vec![format!("hold-{crash}")],
                "已开始的阻塞调用只进入执行一次，不能在取消、崩溃重开或退回后重放"
            );
            assert!(!never_marker.exists(), "停在已登记状态的后续槽位从未执行");
            assert_eq!(provider.captured_requests().len(), count);
            windows.push(json!({"turn":turn,"active":active,"closed":closed,"crash":crash}));
            turns.push(turn);
        }
        std::fs::remove_file(&profile).unwrap();
        std::fs::remove_file(beta.join(".lattice/agents/operator/agent.toml")).unwrap();
        world
            .register_key(
                lattice_system_harness::ProviderFixture::chat_completions("operator"),
                None,
            )
            .unwrap();
        let mut alpha_turns = Vec::new();
        for turn in &turns {
            alpha_turns.push(stage(&world, &spec, &mut evidence, sid, turn));
        }
        beta_read(&["session", "log", &beta_sid], &mut evidence);
        beta_read(&["--json", "session", "log", &beta_sid], &mut evidence);
        let beta_reopened: Value = serde_json::from_slice(
            &beta_read(&["--json", "session", "turn", &beta_tid], &mut evidence).stdout,
        )
        .unwrap();
        assert_eq!(beta_reopened, beta_turn);

        let outcomes: BTreeSet<_> = alpha_turns
            .iter()
            .flat_map(|turn| turn["steps"].as_array().unwrap())
            .flat_map(|step| step["slots"].as_array().unwrap())
            .map(|slot| slot["outcome"].as_str().unwrap())
            .collect();
        assert_eq!(
            outcomes,
            BTreeSet::from(["succeeded", "failed", "not_executed", "indeterminate"])
        );
        for (turn_list, expected_sid) in [
            (alpha_turns.as_slice(), sid),
            (std::slice::from_ref(&beta_reopened), beta_sid.as_str()),
        ] {
            for detail in turn_list {
                assert_eq!(detail["session_id"], expected_sid);
                for step in detail["steps"].as_array().unwrap() {
                    for slot in step["slots"].as_array().unwrap() {
                        assert_eq!(slot["binding"]["session_id"], expected_sid);
                        assert_eq!(slot["binding"]["turn_id"], detail["turn_id"]);
                    }
                }
                let text = detail.to_string();
                // 槽位详情只保留绑定摘要、结果摘要与错误机器码，不暴露参数正文、结果正文、错误原文或参数模式。
                for private in [
                    "private-small-",
                    "private-result-",
                    "private-large-",
                    "private-error-detail",
                    "absent-private.txt",
                    "beta-private",
                    "never-private",
                    "input_schema",
                ] {
                    assert!(!text.contains(private), "轮次详情泄露了私有材料 {private}");
                }
            }
        }
        assert_eq!(marker_lines(&alpha_log).len(), 19);
        assert_eq!(marker_lines(&beta_marker), vec!["beta-line"]);
        assert!(!never_marker.exists());
        assert_eq!(provider.captured_requests().len(), 4);
        assert_eq!(beta_provider.captured_requests().len(), 2);
        evidence
            .record_json(
                "state-summary",
                &json!({
                    "alpha_turns": alpha_turns,
                    "beta_turn": beta_reopened,
                    "windows": windows,
                }),
            )
            .unwrap();
        evidence.record_captures(provider.captured_requests());
        evidence.record_captures(beta_provider.captured_requests());
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        beta_provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn r2_s2_multicall_reconnect_busy_sigkill_preserves_unclosed_step() {
    let (world, spec) = support::direct_world("r2-s2-vertical", "vertical", "");
    world.set_env(TEST_TOOLS, "read_note,write_marker");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let created_path = world.project_dir().join("created.txt");
        let must_not_exist_path = world.project_dir().join("must-not-exist.txt");
        let calls_log = world.root().join("calls.log");
        let first = vec![
            chunk(json!({"content":"first text"})),
            chunk(json!({"reasoning_content":"first reason"})),
            chunk(calls("first", &created_path, &calls_log)),
            end(),
        ];
        let mut second: Vec<_> = (0..70)
            .map(|i| {
                chunk(if i % 2 == 0 {
                    json!({"content":format!("t{i:02};")})
                } else {
                    json!({"reasoning_content":format!("r{i:02};")})
                })
            })
            .collect();
        second.push(chunk(json!({"content":"t70;"})));
        second.push(chunk(calls("second", &must_not_exist_path, &calls_log)));
        second.push(end());
        provenance(
            &world,
            &mut evidence,
            json!({"test":"r2_s2_multicall_reconnect_busy_sigkill_preserves_unclosed_step","first":first,"second":second}),
        );
        let (mut provider, gate) = FakeLlmServer::start_segmented(
            SseScript::Sequence {
                scripts: vec![
                    SseScript::Chunks { chunks: first },
                    SseScript::Chunks { chunks: second },
                    SseScript::plain("new branch complete"),
                ],
            },
            budget.cap_timeout(spec.step_timeout()),
        )
        .unwrap();
        world.start_daemon().expect("显式启动后台");
        world
            .wire_provider(
                lattice_system_harness::ProviderFixture::chat_completions("vertical"),
                &provider,
                FAKE_API_KEY,
            )
            .unwrap();
        let ack = world.root().join("barrier.json");
        world.set_env(BARRIER, "invocation_started:1:72");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let frontend = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: vec![
                        "--json".into(),
                        "session".into(),
                        "send".into(),
                        "original input".into(),
                        "--agent".into(),
                        "vertical".into(),
                    ],
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let (sid, tid) = running_turn(&world, &spec, &mut evidence);
        evidence
            .record_json("accepted", &accepted_detail(&world, &spec, &tid))
            .unwrap();
        for i in 1..=5 {
            gate.wait_until_stalled(i, budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            gate.release_next(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }
        gate.wait_until_stalled(6, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let first_done = stage(&world, &spec, &mut evidence, &sid, &tid);
        assert_eq!(first_done["steps"][0]["end"], json!({"end":"continue"}));
        let slots = first_done["steps"][0]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 3);
        assert!(slots.iter().all(|v| v["outcome"] == "succeeded"));
        assert_eq!(marker_lines(&created_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["first-read", "first-tail"]);
        // 第一次观察在第二步生成前断开；之后重新开始的观察不依赖它看到过什么。
        let cut = watch(&world, &spec, &sid);
        assert!(cut.view.head.as_ref().unwrap().owner);
        assert_eq!(
            step_progress(&cut.view, 2),
            Some(&StepProgress::Closed(StepEnd::Continue))
        );
        evidence
            .record_json("before-disconnect", &json!(cut.received))
            .unwrap();
        drop(cut);
        let detached = frontend.kill_and_wait().unwrap();
        support::assert_forced_kill(&detached);
        assert!(detached.stdout_complete && detached.stderr_complete);
        evidence.record_command("仅终止前端进程而后台继续运行", &detached);
        assert_eq!(world.daemon_pids().unwrap(), vec![daemon_pgid]);
        for i in 6..=75 {
            gate.wait_until_stalled(i, budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            gate.release_next(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }
        gate.wait_until_stalled(76, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let mut expected: Vec<_> = (0..70)
            .map(|i| {
                if i % 2 == 0 {
                    segment(SegmentKind::Text, &format!("t{i:02};"))
                } else {
                    segment(SegmentKind::Reasoning, &format!("r{i:02};"))
                }
            })
            .collect();
        // 新的观察者从这次尝试的开头收到已生成的文字，之后只收到接在后面的部分。
        let mut resumed = watch(&world, &spec, &sid);
        resumed.until(deadline(&world, &spec), "前 70 段流式文本", |view| {
            view.texts.get(&(3, 0)).is_some_and(|text| text.len() == 70)
        });
        assert_eq!(resumed.view.texts[&(3, 0)], expected);
        let first_text = resumed
            .received
            .iter()
            .find(|message| message["value"]["type"] == "text")
            .unwrap();
        assert_eq!(first_text["value"]["offset"], 0);
        evidence
            .record_json("reconnected-midway", &json!(resumed.received))
            .unwrap();
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.wait_until_stalled(77, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        resumed.until(deadline(&world, &spec), "第 71 段流式文本", |view| {
            view.texts[&(3, 0)].len() == 71
        });
        let sent: usize = expected.iter().map(|segment| segment.text.len()).sum();
        let appended = resumed.received.last().unwrap();
        assert_eq!(
            appended["value"],
            json!({"type":"text","node":3,"attempt":0,"offset":sent,
                "segments":[{"kind":"text","text":"t70;"}]})
        );
        expected.push(segment(SegmentKind::Text, "t70;"));
        drop(resumed);
        for (index, request) in [
            submit_request(&world, OTHER, &sid, "must be busy"),
            configure_request(&world, json!({"existing":sid}), Some("vertical"), None, None),
            json!({"operation":"rewind","session_id":sid,"target":2,"workspace":support::path_bytes(world.project_dir())}),
        ]
        .into_iter()
        .enumerate()
        {
            let rejected = ipc(&world, timeout(&world, &spec), request);
            assert_eq!(rejected["value"]["kind"], "busy", "{rejected}");
            evidence
                .record_json(&format!("busy-{index}"), &rejected)
                .unwrap();
        }
        // 同一轮次标识再次提交不找回原请求，而是先于会话存在性返回冲突；不会建立额外会话。
        let reused = ipc(
            &world,
            timeout(&world, &spec),
            submit_request(&world, &tid, SESSION, "original input"),
        );
        assert_eq!(reused["response"], "error", "{reused}");
        assert_eq!(reused["value"]["kind"], "conflict");
        assert_eq!(reused["value"]["conflict"], "turn_id_used");
        evidence.record_json("turn-id-used", &reused).unwrap();
        assert_eq!(
            read_json(&world, &spec, &mut evidence, &["--json", "session", "list"])
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(provider.captured_requests().len(), 2);
        let log = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", &sid],
        );
        assert_eq!(log["nodes"].as_array().unwrap().len(), 4);
        // 同一后台的第二个会话在轮次 A 的闸门放行前到达独立 provider，证明并非全局排队。
        let mut peer =
            support::wire_fake_llm(&world, "vertical", SseScript::plain("parallel session"));
        cli(
            &world,
            &spec,
            &mut evidence,
            &[
                "--json", "session", "send", "parallel", "--agent", "vertical",
            ],
            0,
        );
        assert_eq!(peer.captured_requests().len(), 1);
        peer.shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        world
            .wire_provider(
                lattice_system_harness::ProviderFixture::chat_completions("vertical"),
                &provider,
                FAKE_API_KEY,
            )
            .unwrap();
        gate.release(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
        assert_eq!(marker["barrier"], "invocation_started");
        assert_eq!(marker["turn_id"], tid);
        assert_eq!(marker["session_id"], sid);
        assert_eq!(marker["step"], 1);
        assert_eq!(marker["part"], 72);
        evidence.record_json("barrier", &marker).unwrap();
        assert_eq!(world.daemon_pids().unwrap(), vec![daemon_pgid]);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{daemon_pgid}/stat")).unwrap();
            if stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('T')
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        evidence.record_json("daemon-identity",&json!({"pid":daemon_pgid,"pgid":daemon_pgid,"state_root":world.session_store_dir().parent(),"binary":support::daemon_driver().binary_path(),"stopped":true})).unwrap();
        let killed = world.kill_daemon().expect("强制终止屏障处的自有后台");
        support::assert_forced_kill(&killed);
        assert!(killed.stdout_complete && killed.stderr_complete);
        evidence.record_command("向停在屏障处的后台发送 SIGKILL", &killed);
        assert!(world.daemon_pids().unwrap().is_empty());
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        world.start_daemon().expect("崩溃后显式重启后台");
        let reopened = stage(&world, &spec, &mut evidence, &sid, &tid);
        assert_eq!(reopened["summary"]["outcome"], "failed");
        assert_eq!(reopened["steps"][0], first_done["steps"][0]);
        let slots = reopened["steps"][1]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0]["outcome"], "succeeded");
        assert_eq!(slots[1]["progress"]["state"], "started");
        assert_eq!(slots[2]["progress"]["state"], "registered");
        assert_eq!(slots[1]["invocation_id"], marker["invocation_id"]);
        // 重启后不必先观察那一轮：会话头直接说明它没有占有方，生成中的文字随进程消失。
        let fresh = watch(&world, &spec, &sid);
        let head = fresh.view.head.as_ref().unwrap();
        assert!(!head.owner);
        assert_eq!(head.turn_id.as_deref(), Some(tid.as_str()));
        assert_eq!(head.position, 3);
        assert!(fresh.view.texts.is_empty());
        let unclosed = fresh.view.entries[&3].step().unwrap();
        assert_eq!(merge_segments(&unclosed.reply), expected);
        evidence
            .record_json("read-only-reopen", &json!(fresh.received))
            .unwrap();
        drop(fresh);
        assert_eq!(provider.captured_requests().len(), 2);
        assert!(!must_not_exist_path.exists());
        assert_eq!(marker_lines(&created_path), vec!["durable"]);
        assert_eq!(
            marker_lines(&calls_log),
            vec!["first-read", "first-tail", "second-read"]
        );
        let moved = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", &sid, "2"],
        );
        assert_eq!(moved["current"], 2);
        let closed = stage(&world, &spec, &mut evidence, &sid, &tid);
        assert_eq!(closed["summary"]["outcome"], "failed");
        assert_eq!(closed["summary"]["notice"]["level"], "error");
        assert_eq!(closed["steps"][0], first_done["steps"][0]);
        assert_eq!(closed, reopened, "回退不得改动既有轮次详情");
        let stopped = &closed["steps"][1];
        assert_eq!(stopped["end"]["end"], "stop");
        assert_eq!(closed["steps"][1]["node"], 3);
        assert_eq!(stopped["slots"][0], slots[0]);
        assert_eq!(stopped["slots"][1]["outcome"], "indeterminate");
        assert_eq!(stopped["slots"][2]["outcome"], "not_executed");
        assert_eq!(
            stopped["slots"][1]["reason"],
            json!({"kind":"indeterminate","value":"no_result"})
        );
        // 没轮到的槽位不带原因；停止原因只记在步骤的 `end.cause`。
        assert!(stopped["slots"][2]["reason"].is_null());
        // 崩溃发生在槽位启动前后，停止原因都是进程退出。
        assert_eq!(stopped["end"]["cause"], json!({"cause":"process_exit"}));
        // 未关闭的末端步骤与它之前的节点一样作为条目给出，并带这一轮的结局。
        read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", &sid, "3"],
        );
        let current = watch(&world, &spec, &sid);
        let entries = current.view.raw_entries();
        assert_eq!(entries.len(), 3);
        assert_paired_entries(&entries, &closed);
        let content = current.view.entries[&3].step().unwrap();
        assert_eq!(content.slots.len(), 3);
        assert_eq!(merge_segments(&content.reply), expected);
        evidence
            .record_json("complete-entries", &json!(current.received))
            .unwrap();
        read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", &sid, "2"],
        );
        assert_eq!(
            read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", &tid]
            ),
            closed
        );
        let log = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", &sid],
        );
        assert_eq!(log["nodes"].as_array().unwrap().len(), 4);
        assert_eq!(log["session"]["current"], 2);
        assert!(!must_not_exist_path.exists());
        assert_eq!(marker_lines(&created_path), vec!["durable"]);
        assert_eq!(
            marker_lines(&calls_log),
            vec!["first-read", "first-tail", "second-read"]
        );
        assert_eq!(provider.captured_requests().len(), 2);
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "send", "new input", "--session", &sid],
            0,
        );
        let captures = provider.captured_requests();
        assert_eq!(captures.len(), 3);
        assert!(
            !captures[2].raw["messages"]
                .to_string()
                .contains("must-not-exist")
        );
        assert!(
            captures[2].raw["messages"]
                .to_string()
                .contains("first text")
        );
        assert!(!must_not_exist_path.exists());
        assert_eq!(marker_lines(&created_path), vec!["durable"]);
        assert_eq!(
            marker_lines(&calls_log),
            vec!["first-read", "first-tail", "second-read"]
        );
        evidence.record_captures(captures);
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        evidence.record_json("state-summary",&json!({"turn":closed,"created_lines":marker_lines(&created_path),"calls_log":marker_lines(&calls_log),"file_blake3":blake3::hash(&std::fs::read(&created_path).unwrap()).to_hex().to_string(),"provider_requests":3,"peer_requests":1})).unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn crash_start_cannot_reset_an_expired_scenario_budget() {
    let (world, spec) = support::direct_world("crash-budget-expired", "budget", "");
    let budget = lattice_system_harness::ScenarioBudget::new(Some(Duration::ZERO));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        support::crash::start(&world, &spec, &budget)
    }));
    let panic = result.expect_err("崩溃屏障启动必须拒绝已过期的场景预算");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("场景预算超时触发的 panic 必须携带文本消息");
    // 只允许实际耗时变化；场景身份、预算和完整诊断都必须来自预算检查。
    let prefix = format!("场景 '{}' 超出总预算 0ns（已耗时 ", spec.name);
    let elapsed = message
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix("）；多步骤序列必须在整场景预算内结束"))
        .expect("崩溃屏障启动必须专门因整场景预算耗尽而触发 panic");
    assert!(!elapsed.is_empty(), "预算耗尽 panic 必须报告已消耗的时间");
    assert!(world.daemon_pids().unwrap().is_empty());
}

/// 条目中这一轮的每个步骤必须与详情逐槽位配对，不只比较调用数；未关闭的末端步骤同样在条目中。
fn assert_paired_entries(entries: &[&Value], turn: &Value) {
    let steps = turn["steps"].as_array().unwrap();
    let mut ids = std::collections::BTreeSet::new();
    for (ordinal, step) in steps.iter().enumerate() {
        assert_eq!(step["key"]["ordinal"], ordinal);
        let node = step["node"].as_u64().unwrap();
        let entry = entries.iter().find(|entry| entry["node"] == node).unwrap();
        // 条目携带的步骤详情就是 `session turn` 给出的那一步；结局只随最后一步给出。
        assert_eq!(entry["step"], *step);
        if ordinal + 1 < steps.len() {
            assert_eq!(step["progress"]["progress"], "closed");
            assert_eq!(step["end"], json!({"end":"continue"}));
            assert!(entry.get("summary").is_none(), "{entry}");
        } else {
            assert_eq!(entry["summary"], turn["summary"]);
        }
        assert_eq!(entry["kind"], "step");
        let calls: Vec<_> = entry["reply"]["assistant"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(part, value)| {
                value
                    .pointer("/semantic/tool_call/call")
                    .map(|call| (part, call))
            })
            .collect();
        let results = entry["reply"]["results"].as_array();
        let slots = step["slots"].as_array().unwrap();
        assert_eq!(calls.len(), slots.len());
        if let Some(results) = results {
            assert_eq!(results.len(), slots.len());
        }
        for (index, ((part, call), slot)) in calls.iter().zip(slots).enumerate() {
            assert!(ids.insert(call["invocation_id"].as_str().unwrap()));
            assert_eq!(call["invocation_id"], slot["invocation_id"]);
            assert_eq!(call["name"], slot["binding"]["method"]);
            assert_eq!(call["address"]["part_ordinal"], *part);
            assert_eq!(
                call["address"]["message"],
                json!({"session_id":turn["session_id"],"turn_id":turn["turn_id"],"model_step_ordinal":ordinal})
            );
            if slot["progress"]["state"] == "terminal"
                && let Some(result) = results.and_then(|list| list.get(index))
            {
                assert_eq!(result["invocation_id"], call["invocation_id"]);
                assert_eq!(result["name"], call["name"]);
                assert_eq!(result["payload"]["outcome"], slot["outcome"]);
            }
        }
    }
    let actual_nodes: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry["kind"] == "step" && entry["step"]["key"]["turn_id"] == turn["turn_id"]
        })
        .map(|entry| entry["node"].as_u64().unwrap())
        .collect();
    let expected_nodes: Vec<_> = steps
        .iter()
        .map(|step| step["node"].as_u64().unwrap())
        .collect();
    assert_eq!(actual_nodes, expected_nodes);
    let last = steps.last().unwrap();
    assert_eq!(turn["summary"]["progress"], last["progress"]);
    let end = &last["end"];
    let outcome = if end["end"] == "finish" {
        "completed"
    } else if end["cause"]["cause"] == "cancelled" {
        "cancelled"
    } else {
        "failed"
    };
    assert_eq!(turn["summary"]["outcome"], outcome);
}

#[test]
fn cli_recovers_accepted_receipt_after_backend_crash() {
    let (world, spec) = support::direct_world("cli-recovered-acceptance", "recover", "");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provenance(
            &world,
            &mut evidence,
            json!({
                "test":"cli_recovers_accepted_receipt_after_backend_crash",
                "barrier":"turn_accepted", "recovery":"original CLI queries original TurnId after restart"
            }),
        );
        world.start_daemon().expect("显式启动后台");
        let mut provider =
            support::wire_fake_llm(&world, "recover", SseScript::plain("must not run"));
        let ack = world.root().join("accepted.json");
        world.set_env(BARRIER, "turn_accepted");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let frontend = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "recover this input",
                        "--agent",
                        "recover",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
        assert_eq!(marker["barrier"], "turn_accepted");
        let sid = marker["session_id"].as_str().unwrap();
        let tid = marker["turn_id"].as_str().unwrap();
        evidence
            .record_json("accepted-before-receipt", &marker)
            .unwrap();
        // CLI 尚未收到回执；暂停它直到后台重启就绪，排除找回查询撞上重启空窗。
        let frontend_pgid = i32::try_from(frontend.pgid()).unwrap();
        assert_ne!(frontend.pgid(), daemon_pgid);
        // SAFETY: 驱动已核验这是场景自有前端的独立进程组。
        assert_eq!(unsafe { libc::killpg(frontend_pgid, libc::SIGSTOP) }, 0);
        let pause_deadline = Instant::now() + budget.cap_timeout(Duration::from_secs(2));
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{frontend_pgid}/stat")).unwrap();
            if stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('T')
            {
                break;
            }
            assert!(
                Instant::now() < pause_deadline,
                "前端未能在后台崩溃前进入 SIGSTOP 暂停状态"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        evidence
            .record_json(
                "recovery-window",
                &json!({
                    "frontend_pgid":frontend_pgid,"backend_pgid":daemon_pgid,
                    "frontend_state":"T","restart_before_frontend_continues":true
                }),
            )
            .unwrap();
        support::crash::kill_backend(&world, daemon_pgid, &mut evidence, &budget);
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        let _restarted_pgid = support::crash::start(&world, &spec, &budget);
        // SAFETY: 同一个场景自有前端仍由 `RunningCommand` 持有，尚未回收。
        assert_eq!(unsafe { libc::killpg(frontend_pgid, libc::SIGCONT) }, 0);
        let output = frontend.wait(None).unwrap();
        evidence.record_command("原 CLI 恢复运行后找回已接受回执", &output);
        assert!(output.is_clean_exit(1), "{}", output.summary());
        let parsed = parse_send_stdout(&output.stdout, output.exit_code());
        assert!(
            parsed.malformed_lines.is_empty(),
            "{:?}",
            parsed.malformed_lines
        );
        assert_eq!(parsed.sending(), Some((tid, sid)));
        let receipt = parsed.receipt().expect("应有一条回执记录");
        assert!(receipt.recovered);
        assert_eq!(parsed.accepted_turn_id(), Some(tid));
        assert_eq!(parsed.accepted_session_id(), Some(sid));
        assert_eq!(parsed.closed_result(), Some((sid, tid, "failed")));
        let reopened = accepted_detail(&world, &spec, tid);
        assert!(support::same_turn(&support::live_turn(&parsed), &reopened));
        let tree = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(tree["nodes"].as_array().unwrap().len(), 3);
        let sessions = read_json(&world, &spec, &mut evidence, &["--json", "session", "list"]);
        assert_eq!(sessions.as_array().unwrap().len(), 1);
        assert!(provider.captured_requests().is_empty());
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "daemon", "stop"],
            0,
        );
        world.daemon_departed().unwrap();
        let stopped = world.wait_daemon(None).unwrap();
        evidence.record_command("重启后的后台排空并退出", &stopped);
        assert!(stopped.is_clean_exit(0), "{}", stopped.summary());
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn redb_commit_windows_read_conclusions_without_writes_and_preserve_facts() {
    for (name, barrier, mode, final_outcome, requests) in [
        ("accepted", "turn_accepted", "tool", None, 0),
        ("requesting", "request_started", "tool", None, 0),
        ("requesting-second", "request_started:1", "tool", None, 1),
        ("retry", "attempt_stopped:1", "retry", None, 2),
        (
            "nonretry",
            "attempt_stopped:1",
            "nonretry",
            Some("failed"),
            2,
        ),
        ("registered", "calls_registered:1", "tool", None, 2),
        ("started", "invocation_started:1:3", "tool", None, 2),
        ("terminal", "invocation_finished:1:3", "tool", None, 2),
        ("all-terminal", "invocation_finished:1:4", "tool", None, 2),
        ("continue", "step_closed:1", "tool", None, 2),
        ("oversize", "invocation_finished:1:3", "oversize", None, 2),
        ("finish", "step_closed:2", "tool", Some("completed"), 3),
        ("invalid", "step_closed:1", "invalid", Some("failed"), 2),
    ] {
        let (world, spec) = support::direct_world(
            &format!("r2-crash-{name}"),
            "matrix",
            "\n[llm.retry]\nmax_retries = 1\n",
        );
        world.set_env(TEST_TOOLS, "read_note,write_marker");
        let budget = world.budget(&spec);
        let mut evidence = support::evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let first_path = world.project_dir().join("first.txt");
            let kept_path = world.project_dir().join("kept.txt");
            let calls_log = world.root().join("calls.log");
            let batch = |prefix: &str, path: &Path| SseScript::Chunks {
                chunks: vec![
                    chunk(json!({"content":format!("{prefix} text")})),
                    chunk(json!({"reasoning_content":format!("{prefix} reason")})),
                    chunk(calls(prefix, path, &calls_log)),
                    end(),
                ],
            };
            let second = match mode {
                "oversize" => {
                    let mut delta = calls("second", &kept_path, &calls_log);
                    delta["tool_calls"][1]["function"] = json!({"name":"write_marker",
                        "arguments":json!({"action":"oversize","bytes":70_000,"marker_path":calls_log,"marker_line":"second-oversize\n"}).to_string()});
                    SseScript::Chunks {
                        chunks: vec![
                            chunk(json!({"content":"second text"})),
                            chunk(json!({"reasoning_content":"second reason"})),
                            chunk(delta),
                            end(),
                        ],
                    }
                }
                "nonretry" | "retry" => SseScript::Chunks {
                    chunks: vec![
                        json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3}}),
                        json!({"error":{"type":if mode == "retry" {"server_error"} else {"invalid_request_error"},"message":mode}}),
                    ],
                },
                "invalid" => {
                    let mut rejected_end = end();
                    rejected_end["usage"] = json!({
                        "prompt_tokens":10,"completion_tokens":5,"total_tokens":15
                    });
                    SseScript::Chunks {
                        chunks: vec![
                            chunk(json!({"tool_calls":[{
                                "index":0,"id":"outsider","type":"function",
                                "function":{"name":"unlisted_tool",
                                    "arguments":r#"{"note":"outside frozen catalog"}"#}
                            }]})),
                            rejected_end,
                        ],
                    }
                }
                _ => batch("second", &kept_path),
            };
            let script = support::sequence(vec![
                batch("first", &first_path),
                second,
                SseScript::plain("complete"),
            ]);
            provenance(
                &world,
                &mut evidence,
                json!({"test":"redb_commit_windows_read_conclusions_without_writes_and_preserve_facts",
                "case":name,"barrier":barrier,"script":format!("{script:?}")}),
            );
            world.start_daemon().expect("显式启动后台");
            let mut provider = support::wire_fake_llm(&world, "matrix", script);
            let configuration = world.home().join(".lattice/providers.toml");
            let source = std::fs::read_to_string(&configuration).unwrap();
            let set_price = |input, output| {
                std::fs::write(&configuration, format!("{source}\n[providers.local.models.matrix.cost]\ninput = {input}\noutput = {output}\n")).unwrap();
            };
            set_price(2, 10);
            let ack = world.root().join("marker.json");
            world.set_env(BARRIER, barrier);
            world.set_env(ACK, ack.display().to_string());
            let daemon_pgid = support::crash::start(&world, &spec, &budget);
            let frontend = support::driver()
                .start(
                    &world,
                    &LatticeCommand {
                        args: [
                            "--json",
                            "session",
                            "send",
                            "matrix input",
                            "--agent",
                            "matrix",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                        timeout: Some(budget.cap_timeout(spec.step_timeout())),
                    },
                )
                .unwrap();
            let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
            assert_eq!(marker["barrier"], barrier.split(':').next().unwrap());
            let tid = marker["turn_id"].as_str().unwrap();
            if let Some(step) = barrier.split(':').nth(1) {
                assert_eq!(marker["step"], step.parse::<u32>().unwrap());
            }
            if let Some(part) = barrier.split(':').nth(2) {
                assert_eq!(marker["part"], part.parse::<u32>().unwrap());
            }
            evidence.record_json("marker", &marker).unwrap();
            support::crash::kill(&world, daemon_pgid, frontend, &mut evidence, &budget);
            world.unset_env(BARRIER);
            world.unset_env(ACK);
            world.start_daemon().expect("崩溃后显式重启后台");
            set_price(200, 1000);
            let sid = marker["session_id"].as_str().unwrap();
            let before = stage(&world, &spec, &mut evidence, sid, tid);
            assert_eq!(provider.captured_requests().len(), requests);
            assert_eq!(
                before["summary"]["outcome"],
                final_outcome.unwrap_or("failed")
            );
            let observer = watch(&world, &spec, sid);
            let head = observer.view.head.as_ref().unwrap();
            assert!(!head.owner);
            assert_eq!(head.turn_id.as_deref(), Some(tid));
            let entries = observer.view.raw_entries();
            assert_paired_entries(&entries, &before);
            let usage = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "usage", sid],
            );
            assert_eq!(usage["position"], head.position);
            assert_eq!(usage["turns"].as_array().unwrap().len(), 1);
            assert_eq!(usage["turns"][0]["turn_id"], tid);
            assert_eq!(usage["turns"][0]["usage"], before["usage"]);
            assert_eq!(usage["path_total"], before["usage"]);
            assert_eq!(usage["session_total"], before["usage"]);
            assert_eq!(accepted_detail(&world, &spec, tid), before);
            assert_eq!(
                watch(&world, &spec, sid).received,
                observer.received,
                "用量查询与实时观察不得改写轮次详情及会话节点事实"
            );
            let prior = before["steps"].as_array().unwrap();
            for (index, step) in prior.iter().enumerate() {
                for attempt in step["attempts"].as_array().unwrap() {
                    if attempt["progress"]["progress"] == "sent" {
                        assert!(attempt["usage"].is_null());
                        assert_eq!(attempt["usage_kind"], "partial");
                        assert!(attempt["cost"].is_null());
                    } else {
                        let interrupted = index == 1 && matches!(mode, "retry" | "nonretry");
                        let expected = if interrupted {
                            0.000034
                        } else if index == 1 && mode == "invalid" {
                            0.000070
                        } else {
                            0.000012
                        };
                        assert_eq!(
                            attempt["usage_kind"],
                            if interrupted { "partial" } else { "complete" },
                            "{name}: {attempt}"
                        );
                        assert_eq!(attempt["cost"]["exact"], !interrupted, "{name}: {attempt}");
                        let fee = attempt["cost"]["usd"]
                            .as_f64()
                            .expect("已提交尝试应有计费金额");
                        assert!((fee - expected).abs() < 1e-15, "{name}: {attempt}");
                    }
                }
            }
            let last = prior.last().unwrap();
            let expected_progress = match name {
                "accepted" | "continue" => "reserved",
                "requesting" | "requesting-second" | "retry" => "requesting",
                "nonretry" | "finish" | "invalid" => "closed",
                _ => "executing",
            };
            assert_eq!(last["progress"]["progress"], expected_progress);
            assert_eq!(before["summary"]["progress"], last["progress"]);
            for step in &prior[..prior.len() - 1] {
                assert_eq!(step["progress"]["progress"], "closed");
                assert_eq!(step["end"], json!({"end":"continue"}));
            }
            // 当前位点停在这一轮最后写入的步骤节点，无论该步是否已关闭。
            assert_eq!(head.position, last["node"]);
            if final_outcome.is_none() {
                assert_eq!(
                    last["end"],
                    json!({"end":"stop","cause":{"cause":"process_exit"}})
                );
            }
            if matches!(name, "accepted" | "continue") {
                assert!(last["attempts"].as_array().unwrap().is_empty());
            } else {
                let attempt = &last["attempts"][0];
                assert_eq!(last["attempts"].as_array().unwrap().len(), 1);
                assert_eq!(
                    attempt["progress"]["progress"],
                    if matches!(name, "requesting" | "requesting-second") {
                        "sent"
                    } else {
                        "ended"
                    }
                );
                if matches!(name, "requesting" | "requesting-second") {
                    assert_eq!(attempt["end"]["cause"]["cause"], "process_exit");
                } else if matches!(name, "retry" | "nonretry" | "invalid") {
                    assert_eq!(attempt["end"]["end"], "stopped");
                    assert_eq!(
                        attempt["end"]["cause"]["cause"],
                        if name == "invalid" {
                            "invalid_batch"
                        } else {
                            "provider_error"
                        }
                    );
                    if name != "invalid" {
                        assert_eq!(attempt["end"]["cause"]["retryable"], name == "retry");
                    }
                } else {
                    assert_eq!(attempt["end"]["end"], "completed");
                }
                if name == "retry" {
                    assert!(attempt["retry_delay_ms"].as_u64().is_some());
                } else {
                    assert!(attempt["retry_delay_ms"].is_null());
                }
            }
            if requests > 0 {
                assert_eq!(prior[0]["end"], json!({"end":"continue"}));
                assert_eq!(prior[0]["slots"].as_array().unwrap().len(), 3);
                assert!(
                    prior[0]["slots"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(
                            |s| s["progress"]["state"] == "terminal" && s["outcome"] == "succeeded"
                        )
                );
            }
            let slots = prior
                .get(1)
                .and_then(|s| s["slots"].as_array())
                .cloned()
                .unwrap_or_default();
            if matches!(
                name,
                "registered"
                    | "started"
                    | "terminal"
                    | "all-terminal"
                    | "continue"
                    | "oversize"
                    | "finish"
            ) {
                assert_eq!(slots.len(), 3);
                let states: Vec<_> = slots
                    .iter()
                    .map(|s| s["progress"]["state"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    states,
                    match name {
                        "registered" => vec!["registered"; 3],
                        "started" => vec!["terminal", "started", "registered"],
                        "terminal" | "oversize" => vec!["terminal", "terminal", "registered"],
                        _ => vec!["terminal"; 3],
                    }
                );
                for slot in &slots {
                    match slot["progress"]["state"].as_str().unwrap() {
                        "registered" => {
                            assert_eq!(slot["outcome"], "not_executed");
                            assert!(slot["reason"].is_null());
                        }
                        "started" => {
                            assert_eq!(slot["outcome"], "indeterminate");
                            assert_eq!(
                                slot["reason"],
                                json!({"kind":"indeterminate","value":"no_result"})
                            );
                        }
                        "terminal" => assert_eq!(slot["outcome"], "succeeded"),
                        _ => unreachable!(),
                    }
                }
            }
            if name == "oversize" {
                assert_eq!(slots[1]["material"]["kind"], "output_too_large");
                assert!(slots[1]["material"]["byte_length"].as_u64().unwrap() > 65_536);
            }
            if name == "invalid" {
                assert_eq!(
                    last["end"],
                    json!({"end":"stop","cause":{"cause":"invalid_batch"}})
                );
                let mut usage = before["usage"].clone();
                let amount = usage["cost"]["known"]["usd"].take();
                let amount = amount.as_f64().expect("应有已知汇总费用");
                assert!(
                    (amount - 0.000082).abs() < 1e-15,
                    "无效的批次汇总费用：{amount}"
                );
                assert_eq!(
                    usage,
                    json!({"attempts":2,"partial_attempts":0,"kind":"complete",
                        "input":{"known":11,"complete":true,"overflowed":false},
                        "cache_read":{"known":null,"complete":false,"overflowed":false},
                        "cache_write":{"known":null,"complete":false,"overflowed":false},
                        "output":{"known":6,"complete":true,"overflowed":false},
                        "reasoning":{"known":null,"complete":false,"overflowed":false},
                        "cost":{"known":{"usd":null,"exact":true},"unknown_attempts":0,"overflowed":false}})
                );
            }
            if name == "nonretry" {
                assert_eq!(
                    last["end"],
                    json!({"end":"stop","cause":{"cause":"provider_error","retryable":false}})
                );
            }
            let expected_first: Vec<&str> = if requests > 0 {
                vec!["durable"]
            } else {
                Vec::new()
            };
            let expected_kept: Vec<&str> =
                if matches!(name, "terminal" | "all-terminal" | "continue" | "finish") {
                    vec!["durable"]
                } else {
                    Vec::new()
                };
            let expected_calls_log: Vec<&str> = match name {
                "accepted" | "requesting" => Vec::new(),
                "requesting-second" | "retry" | "nonretry" | "registered" | "invalid" => {
                    vec!["first-read", "first-tail"]
                }
                "started" | "terminal" => vec!["first-read", "first-tail", "second-read"],
                "oversize" => {
                    vec!["first-read", "first-tail", "second-read", "second-oversize"]
                }
                "all-terminal" | "continue" | "finish" => {
                    vec!["first-read", "first-tail", "second-read", "second-tail"]
                }
                _ => unreachable!(),
            };
            assert_eq!(marker_lines(&first_path), expected_first, "{name}");
            assert_eq!(marker_lines(&kept_path), expected_kept, "{name}");
            assert_eq!(marker_lines(&calls_log), expected_calls_log, "{name}");
            // 先完整读取并核验，再进行任何会话写操作；旧节点与阶段不能被补写。
            let old_entries: Vec<Value> = entries.into_iter().cloned().collect();
            read_json(
                &world,
                &spec,
                &mut evidence,
                &[
                    "--json",
                    "session",
                    "rewind",
                    sid,
                    &head.position.to_string(),
                ],
            );
            assert_eq!(stage(&world, &spec, &mut evidence, sid, tid), before);
            let mut next_provider =
                support::wire_fake_llm(&world, "matrix", SseScript::plain("new reply"));
            cli(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "send", "new input", "--session", sid],
                0,
            );
            assert_eq!(stage(&world, &spec, &mut evidence, sid, tid), before);
            assert_eq!(provider.captured_requests().len(), requests);
            assert_eq!(next_provider.captured_requests().len(), 1);
            let current = watch(&world, &spec, sid);
            let preserved: Vec<Value> = current
                .view
                .entries
                .values()
                .filter(|entry| entry.node <= head.position)
                .map(|entry| entry.raw.clone())
                .collect();
            assert_eq!(preserved, old_entries);
            assert_eq!(marker_lines(&first_path), expected_first, "{name}");
            assert_eq!(marker_lines(&kept_path), expected_kept, "{name}");
            assert_eq!(marker_lines(&calls_log), expected_calls_log, "{name}");
            evidence.record_json("state-summary", &json!({"case":name,"before":before,"watch":observer.received,"old_entries":old_entries,"provider_requests_before":requests,"new_requests":1,"barrier":marker,"first_lines":marker_lines(&first_path),"kept_lines":marker_lines(&kept_path),"calls_log":marker_lines(&calls_log)})).unwrap();
            evidence.record_captures(provider.captured_requests());
            evidence.record_captures(next_provider.captured_requests());
            provider
                .shutdown(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            next_provider
                .shutdown(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }));
        support::finish_recorded(evidence, result);
    }
}

#[test]
fn persisted_cancel_after_mutation_survives_crash_without_replay() {
    let (world, spec) = support::direct_world("r2-crash-cancelled", "cancelled", "");
    world.set_env(TEST_TOOLS, "read_note,write_marker");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let kept_path = world.project_dir().join("kept.txt");
        let calls_log = world.root().join("calls.log");
        let first_calls = calls("first", &kept_path, &calls_log);
        world.start_daemon().expect("显式启动后台");
        let (mut provider, gate) = support::wire_gated_fake_llm(
            &world,
            "cancelled",
            support::sequence(vec![
                SseScript::Chunks {
                    chunks: vec![chunk(first_calls.clone()), end()],
                },
                SseScript::plain("must not arrive"),
            ]),
        );
        provenance(
            &world,
            &mut evidence,
            json!({"test":"persisted_cancel_after_mutation_survives_crash_without_replay","case":"persisted cancellation after mutation","barrier":"attempt_stopped","first":first_calls,"script":"three calls, then gated plain must not arrive; cancel at request 2"}),
        );
        let ack = world.root().join("marker.json");
        world.set_env(BARRIER, "attempt_stopped");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let frontend = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: vec![
                        "--json".into(),
                        "session".into(),
                        "send".into(),
                        "create then cancel".into(),
                        "--agent".into(),
                        "cancelled".into(),
                    ],
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.wait_until_stalled(2, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let (sid, tid) = running_turn(&world, &spec, &mut evidence);
        let (sid, tid) = (sid.as_str(), tid.as_str());
        let before = accepted_detail(&world, &spec, tid);
        assert_eq!(before["steps"][0]["slots"][0]["outcome"], "succeeded");
        assert_eq!(marker_lines(&kept_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["first-read", "first-tail"]);
        let taken = cancel(&world, &spec, tid);
        assert_eq!(taken["value"]["owned"], true);
        evidence.record_json("cancel", &taken).unwrap();
        let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
        assert_eq!(marker["barrier"], "attempt_stopped");
        assert_eq!(marker["step"], 1);
        assert_eq!(marker["turn_id"], tid);
        evidence.record_json("marker", &marker).unwrap();
        support::crash::kill(&world, daemon_pgid, frontend, &mut evidence, &budget);
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        world.start_daemon().expect("崩溃后显式重启后台");
        let closed = stage(&world, &spec, &mut evidence, sid, tid);
        assert_eq!(closed["summary"]["outcome"], "cancelled");
        assert_eq!(closed["summary"]["notice"]["level"], "info");
        assert_eq!(closed["steps"][0], before["steps"][0]);
        assert_eq!(
            closed["steps"][1]["end"],
            json!({"end":"stop","cause":{"cause":"cancelled"}})
        );
        let observer = watch(&world, &spec, sid);
        assert_paired_entries(&observer.view.raw_entries(), &closed);
        assert_eq!(closed["steps"][0]["slots"].as_array().unwrap().len(), 3);
        evidence
            .record_json("paired-entries", &json!(observer.received))
            .unwrap();
        read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", sid, "0"],
        );
        assert_eq!(
            read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", tid]
            ),
            closed
        );
        assert_eq!(marker_lines(&kept_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["first-read", "first-tail"]);
        assert_eq!(provider.captured_requests().len(), 2);
        evidence
            .record_json(
                "state-summary",
                &json!({"turn":closed,"kept_lines":marker_lines(&kept_path),"calls_log":marker_lines(&calls_log),"provider_requests":2}),
            )
            .unwrap();
        evidence.record_captures(provider.captured_requests());
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn rewind_commit_survives_sigkill_and_keeps_both_branches() {
    for target in [2u64, 0] {
        let (world, spec) =
            support::direct_world(&format!("r2-rewind-crash-{target}"), "rewind", "");
        world.set_env(TEST_TOOLS, "read_note,write_marker");
        let budget = world.budget(&spec);
        let mut evidence = support::evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let kept_path = world.project_dir().join("kept.txt");
            let calls_log = world.root().join("calls.log");
            let script = support::sequence(vec![
                SseScript::Chunks {
                    chunks: vec![chunk(calls("rewind", &kept_path, &calls_log)), end()],
                },
                SseScript::plain("original final"),
                SseScript::plain("fork final"),
            ]);
            provenance(
                &world,
                &mut evidence,
                json!({"test":"rewind_commit_survives_sigkill_and_keeps_both_branches","target":target,"script":format!("{script:?}")}),
            );
            world.start_daemon().expect("显式启动后台");
            let mut provider = support::wire_fake_llm(&world, "rewind", script);
            let ack = world.root().join("rewind-marker.json");
            world.set_env(BARRIER, "rewind_committed");
            world.set_env(ACK, ack.display().to_string());
            let daemon_pgid = support::crash::start(&world, &spec, &budget);
            let sent = cli(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "send", "original", "--agent", "rewind"],
                0,
            );
            let sent = parse_send_stdout(&sent.stdout, sent.exit_code());
            let (sid, tid) = (
                sent.accepted_session_id().unwrap(),
                sent.accepted_turn_id().unwrap(),
            );
            let original = stage(&world, &spec, &mut evidence, sid, tid);
            assert_eq!(marker_lines(&kept_path), vec!["durable"]);
            assert_eq!(marker_lines(&calls_log), vec!["rewind-read", "rewind-tail"]);
            let target_arg = target.to_string();
            let frontend = support::driver()
                .start(
                    &world,
                    &LatticeCommand {
                        args: ["--json", "session", "rewind", sid, &target_arg]
                            .iter()
                            .map(|s| s.to_string())
                            .collect(),
                        timeout: Some(budget.cap_timeout(spec.step_timeout())),
                    },
                )
                .unwrap();
            let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
            assert_eq!(marker["barrier"], "rewind_committed");
            assert_eq!(marker["session_id"], sid);
            assert_eq!(marker["current"], target);
            evidence.record_json("marker", &marker).unwrap();
            support::crash::kill(&world, daemon_pgid, frontend, &mut evidence, &budget);
            world.unset_env(BARRIER);
            world.unset_env(ACK);
            world.start_daemon().expect("崩溃后显式重启后台");
            let reopened = stage(&world, &spec, &mut evidence, sid, tid);
            assert_eq!(reopened, original);
            let log = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "log", sid],
            );
            assert_eq!(log["session"]["current"], target);
            assert_eq!(log["nodes"].as_array().unwrap().len(), 4);
            // 回退后的路径是从根到目标节点：节点 `1..=target` 各对应一条条目。
            let observer = watch(&world, &spec, sid);
            assert_eq!(observer.view.head.as_ref().unwrap().position, target);
            assert_eq!(
                observer.view.entries.keys().copied().collect::<Vec<_>>(),
                (1..=target).collect::<Vec<_>>()
            );
            evidence
                .record_json("rewound-entries", &json!(observer.received))
                .unwrap();
            assert_eq!(provider.captured_requests().len(), 2);
            cli(
                &world,
                &spec,
                &mut evidence,
                &[
                    "--json",
                    "session",
                    "send",
                    "fork",
                    "--session",
                    sid,
                    "--agent",
                    "rewind",
                ],
                0,
            );
            let fork = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "log", sid],
            );
            assert_eq!(fork["nodes"][4]["node"]["parent"], target);
            assert_eq!(fork["nodes"][4]["node"]["id"], 4);
            read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "rewind", sid, "3"],
            );
            assert_eq!(stage(&world, &spec, &mut evidence, sid, tid), original);
            let original_reader = watch(&world, &spec, sid);
            assert_paired_entries(&original_reader.view.raw_entries(), &original);
            assert_eq!(original["steps"][0]["slots"].as_array().unwrap().len(), 3);
            evidence
                .record_json("original-paired-entries", &json!(original_reader.received))
                .unwrap();
            assert_eq!(marker_lines(&kept_path), vec!["durable"]);
            assert_eq!(marker_lines(&calls_log), vec!["rewind-read", "rewind-tail"]);
            let captures = provider.captured_requests();
            assert_eq!(captures.len(), 3);
            assert!(
                !captures[2].raw["messages"]
                    .to_string()
                    .contains("original final")
            );
            if target == 0 {
                assert_eq!(captures[2].raw["messages"].as_array().unwrap().len(), 3);
            }
            evidence.record_json("state-summary", &json!({"target":target,"turn":original,"tree":fork,"kept_lines":marker_lines(&kept_path),"calls_log":marker_lines(&calls_log),"provider_requests":3})).unwrap();
            evidence.record_captures(captures);
            provider
                .shutdown(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }));
        support::finish_recorded(evidence, result);
    }
}

#[test]
fn slow_window_and_closed_snapshot_deliver_exact_history() {
    let (world, spec) = support::direct_world(
        "r2-observation-windows",
        "windows",
        "\n[llm.retry]\nmax_retries = 1\n",
    );
    world.set_env(TEST_TOOLS, "read_note,write_marker");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let created_path = world.project_dir().join("created.txt");
        let calls_log = world.root().join("calls.log");
        let mut chunks: Vec<_> = (0..71)
            .map(|i| {
                chunk(if i % 2 == 0 {
                    json!({"content":format!("text-{i};")})
                } else {
                    json!({"reasoning_content":format!("reason-{i};")})
                })
            })
            .collect();
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        let failed = vec![
            chunk(json!({"content":"discarded partial"})),
            json!({"error":{"type":"server_error","message":"retryable after delta"}}),
        ];
        let first = vec![
            chunk(json!({"content":"tools explanation"})),
            chunk(json!({"reasoning_content":"tools reason"})),
            chunk(calls("first", &created_path, &calls_log)),
            end(),
        ];
        provenance(
            &world,
            &mut evidence,
            json!({"test":"slow_window_and_closed_snapshot_deliver_exact_history",
            "failed":failed,"first":first,"chunks":chunks,"window":64}),
        );
        let (mut provider, gate) = FakeLlmServer::start_segmented(
            support::sequence(vec![
                SseScript::Chunks { chunks: failed },
                SseScript::Chunks { chunks: first },
                SseScript::Chunks { chunks },
                SseScript::plain("next turn"),
            ]),
            budget.cap_timeout(spec.step_timeout()),
        )
        .unwrap();
        world.start_daemon().expect("显式启动后台");
        world
            .wire_provider(
                lattice_system_harness::ProviderFixture::chat_completions("windows"),
                &provider,
                FAKE_API_KEY,
            )
            .unwrap();
        let schedule = world.root().join("schedule");
        std::fs::create_dir(&schedule).unwrap();
        for name in ["turn_closed", "invocation_started"] {
            std::fs::write(schedule.join(format!("{name}.arm")), b"").unwrap();
        }
        world.set_env("LATTICE_TEST_SCHEDULE_DIR", schedule.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let front = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "observe windows",
                        "--agent",
                        "windows",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.wait_until_stalled(2, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let (sid, tid) = running_turn(&world, &spec, &mut evidence);
        let (sid, tid) = (sid.as_str(), tid.as_str());
        let partial = vec![segment(SegmentKind::Text, "discarded partial")];
        let mut live = watch(&world, &spec, sid);
        assert!(live.view.head.as_ref().unwrap().owner);
        live.until(
            deadline(&world, &spec),
            "首次尝试被丢弃的半截文本",
            |view| view.texts.get(&(2, 0)) == Some(&partial),
        );
        for i in 2..=3 {
            gate.wait_until_stalled(i, budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            gate.release_next(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }
        gate.wait_until_stalled(4, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        // 重试提示是步骤条目的一部分，随条目推送，没有单独的事件。
        live.until(
            deadline(&world, &spec),
            "第 0 步出现重试提示",
            |view| {
                view.entries
                    .get(&2)
                    .and_then(|entry| entry.step())
                    .is_some_and(|step| !step.retries.is_empty())
            },
        );
        let live_retry = live.view.entries[&2].step().unwrap().retries.clone();
        assert_eq!(live_retry.len(), 1);
        assert_eq!(live_retry[0].attempt, 0);
        let retry = accepted_detail(&world, &spec, tid);
        assert_eq!(
            retry["steps"][0]["attempts"][0]["end"]["cause"],
            json!({"cause":"provider_error","retryable":true})
        );
        for i in 4..=8 {
            gate.wait_until_stalled(i, budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            gate.release_next(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }
        let tool_pause = wait_for_ack(
            &schedule.join("invocation_started.ready"),
            budget.cap_timeout(spec.step_timeout()),
        );
        // 工具执行暂停期间重新开始观察：条目说明这一步正在执行，回复已写入节点。
        let reconnect = watch(&world, &spec, sid);
        assert_eq!(
            step_progress(&reconnect.view, 2),
            Some(&StepProgress::Executing)
        );
        assert_eq!(
            merge_segments(&reconnect.view.entries[&2].step().unwrap().reply),
            vec![
                segment(SegmentKind::Text, "tools explanation"),
                segment(SegmentKind::Reasoning, "tools reason"),
            ]
        );
        evidence
            .record_json(
                "attempt-and-tool-windows",
                &json!({"retry":retry,"tool_pause":tool_pause,
            "live":live.received,"reconnected":reconnect.received}),
            )
            .unwrap();
        drop(reconnect);
        std::fs::write(schedule.join("invocation_started.release"), b"").unwrap();
        gate.wait_until_stalled(9, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        // 慢观察者：从此不再读取，直到这一轮关闭；它不能阻塞执行，之后读到的条目收敛到关闭后的结果。
        let mut slow = Watcher::open(&world, timeout(&world, &spec), sid);
        for i in 9..=78 {
            gate.wait_until_stalled(i, budget.cap_timeout(spec.step_timeout()))
                .unwrap();
            gate.release_next(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }
        gate.wait_until_stalled(79, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let mut reconstructed: Vec<_> = (0..70)
            .map(|i| {
                if i % 2 == 0 {
                    segment(SegmentKind::Text, &format!("text-{i};"))
                } else {
                    segment(SegmentKind::Reasoning, &format!("reason-{i};"))
                }
            })
            .collect();
        live.until(deadline(&world, &spec), "前 70 段流式文本", |view| {
            view.texts.get(&(3, 0)).is_some_and(|text| text.len() == 70)
        });
        assert_eq!(live.view.texts[&(3, 0)], reconstructed);
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.wait_until_stalled(80, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        live.until(deadline(&world, &spec), "第 71 段流式文本", |view| {
            view.texts[&(3, 0)].len() == 71
        });
        reconstructed.push(segment(SegmentKind::Text, "text-70;"));
        assert_eq!(live.view.texts[&(3, 0)], reconstructed);
        gate.release(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let closed_pause = wait_for_ack(
            &schedule.join("turn_closed.ready"),
            budget.cap_timeout(spec.step_timeout()),
        );
        assert_eq!(closed_pause["turn_id"], tid);
        let closed = accepted_detail(&world, &spec, tid);
        assert_eq!(closed["summary"]["outcome"], "completed");
        // 关闭事务已提交、变化尚未标记：新观察者开头的条目已带收束结局，占有方仍在场。
        assert!(!schedule.join("turn_closed.release").exists());
        let mut observer = watch(&world, &spec, sid);
        assert!(observer.view.head.as_ref().unwrap().owner);
        assert!(turn_closed(&observer.view, tid));
        assert_paired_entries(&observer.view.raw_entries(), &closed);
        let paused: Vec<Value> = observer.view.raw_entries().into_iter().cloned().collect();
        stage(&world, &spec, &mut evidence, sid, tid);
        std::fs::write(schedule.join("turn_closed.release"), b"").unwrap();
        let done = front.wait(None).unwrap();
        evidence.record_command("通知放行后前端命令正常结束", &done);
        assert!(done.is_clean_exit(0), "{}", done.summary());
        let sent = parse_send_stdout(&done.stdout, done.exit_code());
        assert_eq!(sent.closed_result(), Some((sid, tid, "completed")));
        // 读事务可能提前看到尚未标记的提交，标记后对同一节点再推送同一个值：
        // 读完放行后到达的推送，持有的条目不变。
        observer.drain(Duration::from_millis(500));
        let finished: Vec<Value> = observer.view.raw_entries().into_iter().cloned().collect();
        assert_eq!(finished, paused);
        // 单轮跟随前端持有的步骤条目与关闭后的步骤条目逐字段相同；实时观察者与慢观察者持有全部条目。
        assert!(
            sent.entries()
                .iter()
                .map(|entry| &entry.raw)
                .eq(finished.iter().filter(|entry| entry["kind"] == "step"))
        );
        live.until(deadline(&world, &spec), "收束后的全部条目", |view| {
            view.raw_entries().into_iter().eq(finished.iter())
        });
        slow.until(deadline(&world, &spec), "收束后的全部条目", |view| {
            view.raw_entries().into_iter().eq(finished.iter())
        });
        let reply = merge_segments(&observer.view.entries[&3].step().unwrap().reply);
        assert_eq!(reply, reconstructed);
        evidence
            .record_json(
                "closed-before-push",
                &json!({"pause":closed_pause,"watch":observer.received,
            "live":live.received}),
            )
            .unwrap();
        evidence
            .record_json("slow-through-close", &json!(slow.received))
            .unwrap();
        evidence
            .record_json(
                "state-summary",
                &json!({"turn":closed,"daemon":daemon_pgid,"provider_requests":3}),
            )
            .unwrap();
        let captures = provider.captured_requests();
        assert_eq!(captures.len(), 3);
        assert_eq!(captures[0].raw["messages"], captures[1].raw["messages"]);
        assert!(
            !captures[2].raw["messages"]
                .to_string()
                .contains("discarded partial")
        );
        assert!(
            finished
                .iter()
                .all(|entry| !entry["reply"].to_string().contains("discarded partial")),
            "中止尝试的半截文本绝不能成为对话正式回复"
        );
        assert_eq!(closed["steps"][0]["attempts"].as_array().unwrap().len(), 2);
        evidence.record_captures(captures);
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "daemon", "stop"],
            0,
        );
        world.daemon_departed().unwrap();
        let stopped = world.wait_daemon(None).unwrap();
        evidence.record_command("按计划停止后台并等待退出", &stopped);
        assert!(stopped.is_clean_exit(0));
        world.unset_env("LATTICE_TEST_SCHEDULE_DIR");
        world.start_daemon().expect("停止后显式重启后台");
        // 重启后重新开始观察：条目与关闭时相同，重试提示与实时看到的一致，没有生成中的文字。
        let reopened = stage(&world, &spec, &mut evidence, sid, tid);
        assert_eq!(reopened, closed);
        let after_restart = watch(&world, &spec, sid);
        assert!(!after_restart.view.head.as_ref().unwrap().owner);
        assert!(after_restart.view.texts.is_empty());
        assert!(
            after_restart
                .view
                .raw_entries()
                .into_iter()
                .eq(finished.iter())
        );
        assert_eq!(
            after_restart.view.entries[&2].step().unwrap().retries,
            live_retry
        );
        assert_eq!(provider.captured_requests().len(), 3);
        evidence
            .record_json("restart-reconnect", &json!(after_restart.received))
            .unwrap();
        // `history` 读不到当前最后一轮：先提交下一轮，以它的用户消息节点为 `before` 重读这一轮，
        // 与观察者最后持有的条目逐字段相同。
        let next = cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "send", "next turn", "--session", sid],
            0,
        );
        let next = parse_send_stdout(&next.stdout, next.exit_code());
        let lattice_system_harness::ReceiptResult::Accepted { input_nodes, .. } =
            &next.receipt().unwrap().result
        else {
            panic!("预期收到 Accepted 回执");
        };
        let next_user_node = input_nodes[0];
        assert_eq!(next.entries().len(), 1);
        assert_eq!(next.entries()[0].step().unwrap().ordinal, 0);
        let reread =
            support::history(&world, timeout(&world, &spec), sid, next_user_node, 1).unwrap();
        assert_eq!(reread, finished);
        evidence
            .record_json("history-reread", &json!(reread))
            .unwrap();
        assert_eq!(marker_lines(&created_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["first-read", "first-tail"]);
        assert_eq!(provider.captured_requests().len(), 4);
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn cancelled_slot_live_and_crash_share_ordered_closure() {
    for crash in [false, true] {
        let (world, spec) = support::direct_world(&format!("r2-cancel-slot-{crash}"), "slot", "");
        world.set_env(TEST_TOOLS, "read_note,write_marker,hold_call");
        let budget = world.budget(&spec);
        let mut evidence = support::evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let first_path = world.project_dir().join("first.txt");
            let kept_path = world.project_dir().join("kept.txt");
            let never_path = world.project_dir().join("never.txt");
            let calls_log = world.root().join("calls.log");
            let hold_ready = world.root().join("hold.ready");
            let hold_marker = world.root().join("hold.marker");
            let first_calls = calls("first", &first_path, &calls_log);
            let chunks = vec![
                chunk(json!({"content":"create then hold", "tool_calls":[
                    {"index":0,"id":"keep","type":"function","function":{"name":"write_marker","arguments":json!({"action":"append_marker","path":kept_path,"line":"kept\n"}).to_string()}},
                    {"index":1,"id":"hold","type":"function","function":{"name":"hold_call","arguments":json!({"action":"block","ready_path":hold_ready,"marker_path":hold_marker,"marker_line":"hold-started\n"}).to_string()}},
                    {"index":2,"id":"tail","type":"function","function":{"name":"write_marker","arguments":json!({"action":"append_marker","path":never_path,"line":"never\n"}).to_string()}}
                ]})),
                end(),
            ];
            provenance(
                &world,
                &mut evidence,
                json!({"test":"cancelled_slot_live_and_crash_share_ordered_closure","crash":crash,"first":first_calls,"chunks":chunks,"sync":"hold_call ready_path; block until cancellation"}),
            );
            world.start_daemon().expect("显式启动后台");
            let mut provider = support::wire_fake_llm(
                &world,
                "slot",
                support::sequence(vec![
                    SseScript::Chunks {
                        chunks: vec![chunk(first_calls), end()],
                    },
                    SseScript::Chunks { chunks },
                ]),
            );
            let ack = world.root().join("cancel-slot.json");
            if crash {
                world.set_env(BARRIER, "invocation_finished:1:2");
                world.set_env(ACK, ack.display().to_string());
            }
            let daemon_pgid = support::crash::start(&world, &spec, &budget);
            let front = support::driver()
                .start(
                    &world,
                    &LatticeCommand {
                        args: [
                            "--json",
                            "session",
                            "send",
                            "cancel second call",
                            "--agent",
                            "slot",
                        ]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                        timeout: Some(budget.cap_timeout(spec.step_timeout())),
                    },
                )
                .unwrap();
            wait_for_ready(&hold_ready, budget.cap_timeout(spec.step_timeout()));
            let (sid, tid) = running_turn(&world, &spec, &mut evidence);
            let (sid, tid) = (sid.as_str(), tid.as_str());
            let running = accepted_detail(&world, &spec, tid);
            assert_eq!(running["steps"][1]["slots"][0]["outcome"], "succeeded");
            assert_eq!(marker_lines(&first_path), vec!["durable"]);
            assert_eq!(marker_lines(&kept_path), vec!["kept"]);
            assert_eq!(marker_lines(&hold_marker), vec!["hold-started"]);
            let taken = cancel(&world, &spec, tid);
            assert_eq!(taken["value"]["owned"], true);
            evidence.record_json("cancel-taken", &taken).unwrap();
            let mut orphan_before = None;
            if crash {
                let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
                assert_eq!(marker["barrier"], "invocation_finished");
                assert_eq!(marker["part"], 2);
                assert_eq!(marker["turn_id"], tid);
                evidence.record_json("marker", &marker).unwrap();
                support::crash::kill(&world, daemon_pgid, front, &mut evidence, &budget);
                world.unset_env(BARRIER);
                world.unset_env(ACK);
                world.start_daemon().expect("崩溃后显式重启后台");
                let orphan = stage(&world, &spec, &mut evidence, sid, tid);
                orphan_before = Some(orphan.clone());
                assert_eq!(orphan["summary"]["outcome"], "cancelled");
                assert_eq!(orphan["summary"]["progress"]["progress"], "executing");
                assert_eq!(
                    orphan["steps"][1]["slots"][1]["reason"],
                    json!({"kind":"indeterminate","value":"cancelled"})
                );
                assert_eq!(
                    orphan["steps"][1]["slots"][2]["progress"]["state"],
                    "registered"
                );
                read_json(
                    &world,
                    &spec,
                    &mut evidence,
                    &["--json", "session", "rewind", sid, "3"],
                );
            } else {
                let done = front.wait(None).unwrap();
                evidence.record_command("实时取消轮次结束", &done);
                assert!(done.is_clean_exit(2), "{}", done.summary());
                cli(
                    &world,
                    &spec,
                    &mut evidence,
                    &["--json", "daemon", "stop"],
                    0,
                );
                world.daemon_departed().unwrap();
                let stopped = world.wait_daemon(None).unwrap();
                evidence.record_command("实时取消分支停止后台", &stopped);
                assert!(stopped.is_clean_exit(0));
                world.start_daemon().expect("停止后显式重启后台");
            }
            let closed = stage(&world, &spec, &mut evidence, sid, tid);
            if let Some(before) = orphan_before {
                assert_eq!(closed, before, "回退必须保留已取消槽位与未收束步骤记录");
            }
            assert_eq!(closed["summary"]["outcome"], "cancelled");
            assert_eq!(closed["summary"]["notice"]["level"], "info");
            assert_eq!(closed["steps"][0], running["steps"][0]);
            let state = &closed["steps"][1];
            assert_eq!(
                state["end"],
                json!({"end":"stop","cause":{"cause":"cancelled"}})
            );
            let slots = state["slots"].as_array().unwrap();
            assert_eq!(slots.len(), 3);
            assert_eq!(slots[0], running["steps"][1]["slots"][0]);
            assert_eq!(slots[1]["outcome"], "indeterminate");
            assert_eq!(
                slots[1]["reason"],
                json!({"kind":"indeterminate","value":"cancelled"})
            );
            assert_eq!(slots[2]["outcome"], "not_executed");
            assert!(slots[2]["reason"].is_null());
            // 实时取消与崩溃恢复后都停在第二步：用户消息与两个步骤各占一条条目，末端步骤带结局。
            let observer = watch(&world, &spec, sid);
            let entries = observer.view.raw_entries();
            assert_eq!(entries.len(), 3);
            assert_paired_entries(&entries, &closed);
            evidence
                .record_json("paired-entries", &json!(observer.received))
                .unwrap();
            assert!(!never_path.exists());
            assert_eq!(marker_lines(&kept_path), vec!["kept"]);
            assert_eq!(marker_lines(&first_path), vec!["durable"]);
            assert_eq!(marker_lines(&calls_log), vec!["first-read", "first-tail"]);
            assert_eq!(marker_lines(&hold_marker), vec!["hold-started"]);
            assert_eq!(provider.captured_requests().len(), 2);
            evidence.record_json("state-summary", &json!({"turn":closed,"first_lines":marker_lines(&first_path),"kept_lines":marker_lines(&kept_path),"hold_lines":marker_lines(&hold_marker),"provider_requests":2,"crash":crash})).unwrap();
            evidence.record_captures(provider.captured_requests());
            provider
                .shutdown(budget.cap_timeout(spec.step_timeout()))
                .unwrap();
        }));
        support::finish_recorded(evidence, result);
    }
}

#[test]
fn dispatch_deadline_tail_is_atomic_and_survives_crash() {
    let (world, spec) = support::direct_world(
        "r2-dispatch-deadline",
        "deadline",
        "\n[llm]\ntimeout_secs = 2\n",
    );
    world.set_env(TEST_TOOLS, "read_note,write_marker");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let prefix_path = world.project_dir().join("prefix.txt");
        let first_path = world.project_dir().join("first.txt");
        let second_path = world.project_dir().join("second.txt");
        let calls_log = world.root().join("calls.log");
        let prefix_calls = calls("prefix", &prefix_path, &calls_log);
        let chunks = vec![
            chunk(json!({"tool_calls":[
                {"index":0,"id":"first","type":"function","function":{"name":"write_marker","arguments":json!({"action":"append_marker","path":first_path,"line":"first\n"}).to_string()}},
                {"index":1,"id":"second","type":"function","function":{"name":"write_marker","arguments":json!({"action":"append_marker","path":second_path,"line":"second\n"}).to_string()}}
            ]})),
            end(),
        ];
        provenance(
            &world,
            &mut evidence,
            json!({"test":"dispatch_deadline_tail_is_atomic_and_survives_crash","first":prefix_calls,"chunks":chunks,"timeout_secs":2,"pause_after":"calls_registered at step1","barrier":"step_closed:1"}),
        );
        world.start_daemon().expect("显式启动后台");
        let (mut provider, gate) = support::wire_gated_fake_llm(
            &world,
            "deadline",
            support::sequence(vec![
                SseScript::Chunks {
                    chunks: vec![chunk(prefix_calls), end()],
                },
                SseScript::Chunks { chunks },
            ]),
        );
        let schedule = world.root().join("schedule");
        std::fs::create_dir(&schedule).unwrap();
        world.set_env("LATTICE_TEST_SCHEDULE_DIR", schedule.display().to_string());
        let ack = world.root().join("deadline.json");
        world.set_env(BARRIER, "step_closed:1");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let front = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "expire before dispatch",
                        "--agent",
                        "deadline",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        gate.wait_until_stalled(2, budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let (sid, tid) = running_turn(&world, &spec, &mut evidence);
        let (sid, tid) = (sid.as_str(), tid.as_str());
        let first = accepted_detail(&world, &spec, tid);
        assert_eq!(first["steps"][0]["end"], json!({"end":"continue"}));
        assert_eq!(marker_lines(&prefix_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["prefix-read", "prefix-tail"]);
        std::fs::write(schedule.join("calls_registered.arm"), b"").unwrap();
        gate.release_next(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        let paused = wait_for_ack(
            &schedule.join("calls_registered.ready"),
            budget.cap_timeout(spec.step_timeout()),
        );
        assert_eq!(paused["turn_id"], tid);
        let before = accepted_detail(&world, &spec, tid);
        assert!(
            before["steps"][1]["slots"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["progress"]["state"] == "registered")
        );
        // 从已命中的登记点再等满冻结预算，确定截止时间已过，而非凭耗时猜测并发顺序。
        std::thread::sleep(Duration::from_secs(2));
        std::fs::write(schedule.join("calls_registered.release"), b"").unwrap();
        let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
        assert_eq!(marker["barrier"], "step_closed");
        assert_eq!(marker["turn_id"], tid);
        evidence
            .record_json(
                "windows",
                &json!({"pause":paused,"before":before,"marker":marker}),
            )
            .unwrap();
        support::crash::kill(&world, daemon_pgid, front, &mut evidence, &budget);
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        world.unset_env("LATTICE_TEST_SCHEDULE_DIR");
        world.start_daemon().expect("崩溃后显式重启后台");
        let closed = stage(&world, &spec, &mut evidence, sid, tid);
        assert_eq!(closed["summary"]["outcome"], "failed");
        assert_eq!(
            closed["steps"][1]["end"],
            json!({"end":"stop","cause":{"cause":"deadline"}})
        );
        assert_eq!(closed["steps"][0], first["steps"][0]);
        let slots = closed["steps"][1]["slots"].as_array().unwrap();
        assert_eq!(slots.len(), 2);
        for slot in slots {
            assert_eq!(slot["outcome"], "not_executed");
            assert!(slot["reason"].is_null());
        }
        let observer = watch(&world, &spec, sid);
        assert_paired_entries(&observer.view.raw_entries(), &closed);
        evidence
            .record_json("paired-entries", &json!(observer.received))
            .unwrap();
        assert_eq!(marker_lines(&prefix_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["prefix-read", "prefix-tail"]);
        read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", sid, "0"],
        );
        assert_eq!(stage(&world, &spec, &mut evidence, sid, tid), closed);
        assert_eq!(marker_lines(&prefix_path), vec!["durable"]);
        assert_eq!(marker_lines(&calls_log), vec!["prefix-read", "prefix-tail"]);
        assert!(!first_path.exists());
        assert!(!second_path.exists());
        assert_eq!(provider.captured_requests().len(), 2);
        evidence
            .record_json(
                "state-summary",
                &json!({"turn":closed,"provider_requests":2,"tail_files_created":false,"prefix_lines":marker_lines(&prefix_path),"calls_log":marker_lines(&calls_log)}),
            )
            .unwrap();
        evidence.record_captures(provider.captured_requests());
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn memory_only_cancel_crash_is_process_exit_and_next_send_runs_once() {
    let (world, spec) = support::direct_world("memory-cancel-crash", "cancel", "");
    world.set_env("TZ", "UTC");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provenance(
            &world,
            &mut evidence,
            json!({"test":"memory_only_cancel_crash_is_process_exit_and_next_send_runs_once",
            "pause":"request_started","cancel":"true before stopped attempt is durable","next":"new input"}),
        );
        world.start_daemon().expect("显式启动后台");
        let mut provider = support::wire_fake_llm(&world, "cancel", SseScript::plain("new reply"));
        let schedule = world.root().join("schedule");
        std::fs::create_dir(&schedule).unwrap();
        std::fs::write(schedule.join("request_started.arm"), b"").unwrap();
        world.set_env("LATTICE_TEST_SCHEDULE_DIR", schedule.display().to_string());
        let ack = world.root().join("crash.json");
        world.set_env(BARRIER, "request_started");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);
        let front = support::driver()
            .start(
                &world,
                &LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "cancel input",
                        "--agent",
                        "cancel",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        let pause = wait_for_ack(
            &schedule.join("request_started.ready"),
            budget.cap_timeout(spec.step_timeout()),
        );
        let (sid, tid) = running_turn(&world, &spec, &mut evidence);
        let (sid, tid) = (sid.as_str(), tid.as_str());
        assert_eq!(pause["turn_id"], tid);
        let before = accepted_detail(&world, &spec, tid);
        let taken = cancel(&world, &spec, tid);
        assert_eq!(
            taken,
            json!({"response":"cancelled","value":{"owned":true}})
        );
        assert_eq!(accepted_detail(&world, &spec, tid), before);
        std::fs::write(schedule.join("request_started.release"), b"").unwrap();
        let marker = wait_for_ack(&ack, budget.cap_timeout(spec.step_timeout()));
        assert_eq!(marker["turn_id"], tid);
        evidence
            .record_json(
                "memory-only-cancel",
                &json!({"before":before,"pause":pause,"taken":taken,"marker":marker}),
            )
            .unwrap();
        support::crash::kill(&world, daemon_pgid, front, &mut evidence, &budget);
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        world.unset_env("LATTICE_TEST_SCHEDULE_DIR");
        world.start_daemon().expect("崩溃后显式重启后台");
        let reopened = stage(&world, &spec, &mut evidence, sid, tid);
        assert_eq!(reopened, before);
        assert_eq!(reopened["summary"]["outcome"], "failed");
        assert!(provider.captured_requests().is_empty());
        let next = cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "send", "new input", "--session", sid],
            0,
        );
        let next = parse_send_stdout(&next.stdout, next.exit_code());
        let old = stage(&world, &spec, &mut evidence, sid, tid);
        assert_eq!(old, reopened, "新发送的轮次不得修改旧轮次记录");
        assert_eq!(old["summary"]["outcome"], "failed");
        assert_eq!(old["summary"]["notice"]["level"], "error");
        assert_eq!(
            old["steps"][0]["end"],
            json!({"end":"stop","cause":{"cause":"process_exit"}})
        );
        assert_eq!(
            old["steps"][0]["attempts"][0]["end"]["cause"]["cause"],
            "process_exit"
        );
        let new = stage(
            &world,
            &spec,
            &mut evidence,
            sid,
            next.accepted_turn_id().unwrap(),
        );
        assert_eq!(new["summary"]["outcome"], "completed");
        let captures = provider.captured_requests();
        assert_eq!(captures.len(), 1);
        let messages = &captures[0].raw["messages"];
        let users: Vec<_> = messages
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].clone())
            .collect();
        assert_eq!(
            users,
            vec![
                json!(format!(
                    "<lattice-context channel=\"cli\" accepted_at=\"{}\">\ncancel input\n</lattice-context>",
                    support::context_time(&old["accepted_at"])
                )),
                json!(support::utc_host_runtime(&support::context_time(
                    &new["accepted_at"]
                ))),
                json!(format!(
                    "<lattice-context channel=\"cli\" accepted_at=\"{}\">\nnew input\n</lattice-context>",
                    support::context_time(&new["accepted_at"])
                )),
            ]
        );
        let tree = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(tree["session"]["current"], 4);
        evidence
            .record_json(
                "state-summary",
                &json!({"old":old,"new":new,"tree":tree,"provider_requests":1}),
            )
            .unwrap();
        evidence.record_captures(captures);
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
    }));
    support::finish_recorded(evidence, result);
}

/// 准入窗口：后台已登记在途的轮次标识、尚未确认提交连接仍在并完成准入之前，由 `admission_registered`
/// 暂停这次提交的任务，后台照常服务其他连接。
#[test]
fn admission_window_reports_in_flight_and_a_departed_submitter_is_not_admitted() {
    let (world, spec) = support::direct_world("admission-window", "admission", "");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provenance(
            &world,
            &mut evidence,
            json!({"test":"admission_window_reports_in_flight_and_a_departed_submitter_is_not_admitted",
            "pause":"admission_registered","script":"plain admitted later"}),
        );
        world.start_daemon().expect("显式启动后台");
        let mut provider =
            support::wire_fake_llm(&world, "admission", SseScript::plain("admitted later"));
        let schedule = world.root().join("schedule");
        std::fs::create_dir(&schedule).unwrap();
        std::fs::write(schedule.join("admission_registered.arm"), b"").unwrap();
        world.set_env("LATTICE_TEST_SCHEDULE_DIR", schedule.display().to_string());
        let _daemon_pgid = support::crash::start(&world, &spec, &budget);
        // 先用只读的 `status` 确认后台说同一协议，再建立草稿会话。
        let status = ipc(
            &world,
            timeout(&world, &spec),
            json!({"operation":"status"}),
        );
        assert_eq!(status["response"], "status", "{status}");
        let configured = ipc(
            &world,
            timeout(&world, &spec),
            configure_request(
                &world,
                json!({"new":SESSION}),
                Some("admission"),
                None,
                None,
            ),
        );
        assert_eq!(configured["response"], "configure", "{configured}");
        let request = submit_request(&world, TURN, SESSION, "admission window");
        let mut pending = Wire::connect(&world, timeout(&world, &spec), &request);
        // 标记出现之前这次提交不能已有回执：已回复说明后台没有在准入前暂停。
        let ready = schedule.join("admission_registered.ready");
        let until = deadline(&world, &spec);
        let marker = loop {
            if let Ok(bytes) = std::fs::read(&ready)
                && let Ok(marker) = serde_json::from_slice::<Value>(&bytes)
            {
                break marker;
            }
            if let Some(reply) = pending.next_within(Duration::from_millis(5)) {
                panic!("提交请求未在 admission_registered 屏障处暂停便已返回：{reply}");
            }
            assert!(
                Instant::now() < until,
                "未在截止时间前等到 admission_registered 屏障确认文件"
            );
        };
        assert_eq!(marker["turn_id"], TURN);
        assert_eq!(marker["session_id"], SESSION);
        evidence.record_json("admission-pause", &marker).unwrap();
        // 请求仍在准入：查询报告在途，CLI 输出在途并退出 0。
        assert_eq!(
            turn_lookup(&world, timeout(&world, &spec), TURN),
            json!({"response":"turn","value":{"status":"in_flight"}})
        );
        let shown = cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "turn", TURN],
            0,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&shown.stdout).unwrap(),
            json!({"status":"in_flight","turn_id":TURN})
        );
        // 同一轮次标识再次提交返回冲突；另一轮次标识或 `configure` 访问同一会话则返回忙。
        let reused = ipc(&world, timeout(&world, &spec), request.clone());
        assert_eq!(reused["value"]["kind"], "conflict", "{reused}");
        assert_eq!(reused["value"]["conflict"], "turn_id_used", "{reused}");
        let racing = ipc(
            &world,
            timeout(&world, &spec),
            submit_request(&world, OTHER, SESSION, "racing"),
        );
        assert_eq!(racing["value"]["kind"], "busy", "{racing}");
        evidence
            .record_json("window-replies", &json!({"reused":reused,"racing":racing}))
            .unwrap();
        // 提交端断开后放行：后台确认连接已不在，不准入；在途登记随之结束，草稿停在根节点。
        drop(pending);
        std::fs::write(schedule.join("admission_registered.release"), b"").unwrap();
        let until = deadline(&world, &spec);
        let settled = loop {
            let lookup = turn_lookup(&world, timeout(&world, &spec), TURN);
            if lookup["value"]["status"] != "in_flight" {
                break lookup;
            }
            assert!(
                Instant::now() < until,
                "提交端断开后该轮次标识仍停留在在途集合中"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(settled["response"], "error", "{settled}");
        assert_eq!(settled["value"]["kind"], "not_found", "{settled}");
        let draft_head = ipc(
            &world,
            timeout(&world, &spec),
            json!({"operation":"head","session_id":SESSION}),
        );
        assert_eq!(draft_head["value"]["position"], 0, "{draft_head}");
        assert_eq!(draft_head["value"]["turn_id"], Value::Null, "{draft_head}");
        assert!(provider.captured_requests().is_empty());
        // 之后用新的轮次标识提交同一个草稿会话，应正常准入并执行。
        let admitted = ipc(
            &world,
            timeout(&world, &spec),
            submit_request(&world, THIRD, SESSION, "admitted"),
        );
        assert_eq!(admitted["value"]["acceptance"], "accepted", "{admitted}");
        assert_eq!(admitted["value"]["turn"]["session_id"], SESSION);
        let mut watcher = watch(&world, &spec, SESSION);
        watcher.until(deadline(&world, &spec), "新准入的轮次收束", |view| {
            turn_closed(view, THIRD)
        });
        assert_eq!(provider.captured_requests().len(), 1);
        evidence
            .record_json(
                "after-release",
                &json!({"lookup":settled,"draft_head":draft_head,"admitted":admitted,"watch":watcher.received}),
            )
            .unwrap();
        stage(&world, &spec, &mut evidence, SESSION, THIRD);
        evidence.record_captures(provider.captured_requests());
        provider
            .shutdown(budget.cap_timeout(spec.step_timeout()))
            .unwrap();
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "daemon", "stop"],
            0,
        );
        world.daemon_departed().unwrap();
        let stopped = world.wait_daemon(None).unwrap();
        evidence.record_command("准入窗口场景停止后台", &stopped);
        assert!(stopped.is_clean_exit(0));
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn accepted_session_settings_and_frozen_turn_reopen_before_receipt() {
    for replacement in [false, true] {
        let (world, spec) = support::direct_world(
            if replacement {
                "copy-replacement-crash"
            } else {
                "copy-first-crash"
            },
            "recover",
            "",
        );
        let budget = world.budget(&spec);
        let mut evidence = support::evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            world.start_daemon().expect("显式启动后台");
            let provider =
                support::wire_fake_llm(&world, "recover", SseScript::plain("copy restart reply"));
            if replacement {
                let configured = ipc(
                    &world,
                    timeout(&world, &spec),
                    configure_request(&world, json!({"new":SESSION}), Some("recover"), None, None),
                );
                assert_eq!(configured["response"], "configure", "{configured}");
                let reply = ipc(
                    &world,
                    timeout(&world, &spec),
                    submit_request(&world, TURN, SESSION, "before replacement"),
                );
                assert_eq!(reply["response"], "acceptance");
                let deadline = deadline(&world, &spec);
                loop {
                    let turn = accepted_detail(&world, &spec, TURN);
                    if turn["summary"]["progress"]["progress"] == "closed" {
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
            }
            world.write_project_file(".lattice/agents/recover/agent.toml", "schema_version=1\n[agent]\nname='recover'\nmodel='local/replacement'\neffort='off'\n[prompt]\nsystem='replacement copy prompt'\n").unwrap();
            let config = world.home().join(".lattice/providers.toml");
            let base = std::fs::read_to_string(&config).unwrap();
            std::fs::write(
                config,
                format!("{base}\n[providers.local.models.replacement]\neffort=['off']\n"),
            )
            .unwrap();
            let ack = world.root().join("copy-accepted.json");
            world.set_env(BARRIER, "turn_accepted");
            world.set_env(ACK, ack.display().to_string());
            let daemon_pgid = support::crash::start(&world, &spec, &budget);
            let session = if replacement {
                json!({"existing":SESSION})
            } else {
                json!({"new":SESSION})
            };
            let configured = ipc(
                &world,
                timeout(&world, &spec),
                configure_request(&world, session, Some("recover"), None, None),
            );
            assert_eq!(configured["response"], "configure", "{configured}");
            let wire = Wire::connect(
                &world,
                timeout(&world, &spec),
                &submit_request(&world, OTHER, SESSION, "accepted replacement"),
            );
            let marker = wait_for_ack(&ack, timeout(&world, &spec));
            assert_eq!(marker["turn_id"], OTHER);
            assert_eq!(provider.captured_requests().len(), usize::from(replacement));
            support::crash::kill_backend(&world, daemon_pgid, &mut evidence, &budget);
            drop(wire);
            world.unset_env(BARRIER);
            world.unset_env(ACK);
            let _restarted_pgid = support::crash::start(&world, &spec, &budget);
            let head = ipc(
                &world,
                timeout(&world, &spec),
                json!({"operation":"head", "session_id":SESSION}),
            );
            assert_eq!(head["value"]["model"], "replacement");
            assert_eq!(head["value"]["effort"], "off");
            assert!(head["value"]["settings_version"].as_str().is_some());
            let mut watcher = Watcher::open(&world, timeout(&world, &spec), SESSION);
            let view = watcher.initial();
            let input_node = if replacement { 3 } else { 1 };
            let start_node = input_node + 1;
            assert_eq!(view.entries[&start_node].step().unwrap().ordinal, 0);
            assert_eq!(view.entries[&start_node].turn_id.as_deref(), Some(OTHER));
            let usage_snapshot = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "usage", SESSION],
            );
            let other_usage = usage_snapshot["turns"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["turn_id"] == OTHER)
                .unwrap();
            assert_eq!(other_usage["start_node"], start_node);
            assert_eq!(other_usage["model"], "replacement");
            let accepted = turn_lookup(&world, timeout(&world, &spec), OTHER);
            assert_eq!(accepted["value"]["turn"]["start_node"], start_node);
            assert_eq!(
                accepted["value"]["turn"]["input_nodes"],
                json!([input_node])
            );
            let duplicate = ipc(
                &world,
                timeout(&world, &spec),
                submit_request(&world, OTHER, SESSION, "accepted replacement"),
            );
            assert_eq!(duplicate["value"]["conflict"], "turn_id_used");
            std::fs::remove_dir_all(world.project_dir().join(".lattice/agents/recover")).unwrap();
            cli(
                &world,
                &spec,
                &mut evidence,
                &[
                    "--json",
                    "session",
                    "send",
                    "resume from copy",
                    "--session",
                    SESSION,
                ],
                0,
            );
            let capture = provider.captured_requests().pop().unwrap();
            assert_eq!(capture.raw["model"], "replacement");
            assert_eq!(capture.raw["reasoning_effort"], "none");
            assert_eq!(
                capture.raw["messages"][0]["content"],
                "replacement copy prompt"
            );
            let tree = read_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "log", SESSION],
            );
            assert_eq!(
                tree["nodes"].as_array().unwrap().len(),
                if replacement { 7 } else { 5 }
            );
            cli(
                &world,
                &spec,
                &mut evidence,
                &["--json", "daemon", "stop"],
                0,
            );
            world.daemon_departed().unwrap();
            assert!(world.wait_daemon(None).unwrap().is_clean_exit(0));
            evidence.record_captures(provider.captured_requests());
            evidence
                .record_json("reopened-profile-head", &head)
                .unwrap();
        }));
        support::finish_recorded(evidence, result);
    }
}

#[test]
fn configure_committed_crash_leaves_single_draft_and_reports_unknown() {
    use lattice_system_harness::{
        ConfigureRecord, ConfigureResult, Receipt, ReceiptResult, SendRecord, Submit,
    };

    let driver = support::driver();
    let (world, spec) = support::direct_world("configure-committed-crash", "recover", "");
    let budget = world.budget(&spec);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        world.start_daemon().expect("显式启动后台");
        let provider =
            support::wire_fake_llm(&world, "recover", SseScript::plain("after configure crash"));
        let ack = world.root().join("configure-committed.json");
        world.set_env(BARRIER, "configure_committed");
        world.set_env(ACK, ack.display().to_string());
        let daemon_pgid = support::crash::start(&world, &spec, &budget);

        // CLI 对新会话先输出 `submit(sending)`，随后 `configure(New)` 在持久创建提交后、回复前停在屏障。
        let frontend = driver
            .start(
                &world,
                &LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "first draft turn",
                        "--agent",
                        "recover",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                    timeout: Some(timeout(&world, &spec)),
                },
            )
            .unwrap();
        let marker = wait_for_ack(&ack, timeout(&world, &spec));
        assert_eq!(marker["barrier"], "configure_committed", "{marker}");
        assert_eq!(marker["turn_id"], Value::Null, "{marker}");
        assert_eq!(marker["current"], 0, "{marker}");
        let sid = marker["session_id"].as_str().unwrap().to_owned();
        assert!(provider.captured_requests().is_empty());

        evidence
            .record_json(
                "crash-processes",
                &json!({
                    "backend_pid": daemon_pgid,
                    "backend_pgid": daemon_pgid,
                    "frontend_pgid": frontend.pgid(),
                    "binary": driver.binary_path(),
                    "state_root": world.session_store_dir().parent(),
                }),
            )
            .unwrap();
        assert_ne!(daemon_pgid, frontend.pgid());
        support::crash::kill_backend(&world, daemon_pgid, &mut evidence, &budget);
        let disconnected = frontend.wait(None).unwrap();
        evidence.record_command("前端观察到 configure 期间后台崩溃", &disconnected);
        assert!(disconnected.is_clean_exit(1), "{}", disconnected.summary());

        // 后台在持久提交后、回复前被杀，单次 `configure` 读不到回复而得到 `transport` 错误，
        // CLI 依次输出 `configure(unknown)` 与 `submit(not_accepted)`，以退出码 1 结束。
        let parsed = parse_send_stdout(&disconnected.stdout, disconnected.exit_code());
        assert!(
            parsed.malformed_lines.is_empty(),
            "{:?}",
            parsed.malformed_lines
        );
        assert_eq!(parsed.records.len(), 3, "{:?}", parsed.records);
        let (tid, sent_sid) = match &parsed.records[0] {
            SendRecord::Submit(Submit::Sending {
                turn_id,
                session_id,
            }) => (turn_id.clone(), session_id.clone()),
            other => panic!("第一条 JSONL 必须是写明身份的 `submit(sending)`：{other:?}"),
        };
        assert_eq!(sent_sid, sid);
        match &parsed.records[1] {
            SendRecord::Configure(ConfigureRecord {
                session_id,
                result: ConfigureResult::Unknown(Some(error)),
            }) => {
                assert_eq!(session_id, &sid);
                assert_eq!(error.kind, "transport", "{error:?}");
            }
            other => panic!("第二条 JSONL 必须是 `configure(unknown)`：{other:?}"),
        }
        assert_eq!(
            parsed.records[2],
            SendRecord::Submit(Submit::Receipt(Receipt {
                turn_id: tid.clone(),
                result: ReceiptResult::NotAccepted,
                recovered: false,
            }))
        );

        // 重启后台后：状态根中只有这一个草稿会话，原轮次未写入，后续在同一会话发送只执行一轮。
        world.unset_env(BARRIER);
        world.unset_env(ACK);
        let _restarted_pgid = support::crash::start(&world, &spec, &budget);
        let list = read_json(&world, &spec, &mut evidence, &["--json", "session", "list"]);
        assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list[0]["session_id"], sid);
        assert_eq!(list[0]["node_count"], 1);
        assert_eq!(list[0]["current"], 0);
        assert_eq!(list[0]["unclosed_turn"], Value::Null);
        let lookup = turn_lookup(&world, timeout(&world, &spec), &tid);
        assert_eq!(lookup["response"], "error", "{lookup}");
        assert_eq!(lookup["value"]["kind"], "not_found", "{lookup}");
        let head = ipc(
            &world,
            timeout(&world, &spec),
            json!({"operation":"head", "session_id":&sid}),
        );
        assert_eq!(head["response"], "head", "{head}");
        assert_eq!(head["value"]["position"], 0);
        assert_eq!(head["value"]["agent"], "recover");
        assert_eq!(head["value"]["turn_id"], Value::Null);
        let duplicate_new = ipc(
            &world,
            timeout(&world, &spec),
            configure_request(&world, json!({"new":&sid}), Some("recover"), None, None),
        );
        assert_eq!(duplicate_new["value"]["conflict"], "session_exists");

        let resumed = cli(
            &world,
            &spec,
            &mut evidence,
            &[
                "--json",
                "session",
                "send",
                "continue after configure crash",
                "--session",
                &sid,
            ],
            0,
        );
        let resumed_parsed = parse_send_stdout(&resumed.stdout, resumed.exit_code());
        support::assert_accepted_and_closed(&resumed_parsed).unwrap();
        let resumed_tid = resumed_parsed.accepted_turn_id().unwrap().to_owned();
        assert_eq!(provider.captured_requests().len(), 1);
        let after_list = read_json(&world, &spec, &mut evidence, &["--json", "session", "list"]);
        assert_eq!(after_list.as_array().unwrap().len(), 1, "{after_list}");
        assert_eq!(after_list[0]["session_id"], sid);
        assert_eq!(after_list[0]["node_count"], 3);
        let tree = read_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", &sid],
        );
        assert_eq!(tree["nodes"].as_array().unwrap().len(), 3);
        stage(&world, &spec, &mut evidence, &sid, &resumed_tid);
        evidence.record_captures(provider.captured_requests());
        cli(
            &world,
            &spec,
            &mut evidence,
            &["--json", "daemon", "stop"],
            0,
        );
        world.daemon_departed().unwrap();
        assert!(world.wait_daemon(None).unwrap().is_clean_exit(0));
    }));
    support::finish_recorded(evidence, result);
}
