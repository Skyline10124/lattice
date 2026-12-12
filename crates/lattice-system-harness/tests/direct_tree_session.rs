// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 会话树的真实二进制场景：首次提交建立会话，`rewind` 到任意节点后提交从该节点分叉、原分支
//! 保留、发给模型的上下文是根到该节点的路径；状态根中存在旧版存储时拒绝打开并指出路径与版本；
//! 经公开 IPC 投喂、编辑上下文与触发时核对期望位置。

use lattice_system_harness::{
    FAKE_API_KEY, FakeLlmServer, LatticeDriver, ProviderFixture, ScenarioEvidence, ScenarioSpec,
    ScenarioWorld, SessionSendDriver, SseScript,
};
use serde_json::Value;

#[test]
fn first_prompt_is_the_only_session_creation_and_request() {
    let spec = ScenarioSpec::direct_local("r2-first-prompt");
    let world = ScenarioWorld::new(&spec.name).unwrap();
    let fixture = ProviderFixture::chat_completions("reader");
    world
        .write_agent_profile("reader", &fixture.model_ref().unwrap())
        .unwrap();
    world.init_git_project().unwrap();
    world.budget(&spec);
    // 后台以 UTC 启动，随后前端 CLI 改用非整点时区 Asia/Kathmandu (+05:45)，核验 client 优先于 host。
    world.set_env("TZ", "UTC");
    world.start_daemon().expect("显式启动后台");
    world.set_env("TZ", "Asia/Kathmandu");
    let mut provider = FakeLlmServer::start(SseScript::plain("answer")).unwrap();
    world
        .wire_provider(fixture, &provider, FAKE_API_KEY)
        .unwrap();
    let driver = LatticeDriver::from_env().unwrap();
    let mut evidence =
        ScenarioEvidence::new(&world, &spec.name, [FAKE_API_KEY.to_owned()]).unwrap();
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let send = SessionSendDriver::new(&driver, &world, &spec, "reader");
        assert_eq!(send.session_id(), None);
        assert!(
            !world.session_store_dir().join("lattice.redb").exists(),
            "构造发送驱动本身不得创建会话存储"
        );
        let result = send.send("first real input").unwrap();
        evidence.record_command("首轮真实发送", &result.command);
        support::assert_clean_send(&result).unwrap();
        assert!(result.command.is_clean_exit(0), "{:?}", result.command);
        assert!(
            result.malformed_lines.is_empty(),
            "{:?}",
            result.malformed_lines
        );
        let sid = result.accepted_session_id().expect("应有已接受的会话标识");
        let tid = result.accepted_turn_id().expect("应有已接受的轮次标识");
        // CLI 在发出请求前生成并输出身份，先经 `configure(New)` 建立草稿再提交本轮。
        assert_eq!(result.sending(), Some((tid, sid)));
        assert_eq!(result.configures().count(), 1);
        let list = send.run_command(&["--json", "session", "list"]).unwrap();
        evidence.record_command("查询会话列表", &list);
        let list: Value = serde_json::from_slice(&list.stdout).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["session_id"], sid);
        let log = send
            .run_command(&["--json", "session", "log", sid])
            .unwrap();
        evidence.record_command("查询会话树日志", &log);
        assert!(log.is_clean_exit(0));
        let tree: Value = serde_json::from_slice(&log.stdout).unwrap();
        assert_eq!(tree["nodes"].as_array().unwrap().len(), 3);
        let detail = send
            .run_command(&["--json", "session", "turn", tid])
            .unwrap();
        evidence.record_command("查询轮次详情", &detail);
        assert!(detail.is_clean_exit(0));
        let detail: Value = serde_json::from_slice(&detail.stdout).unwrap();
        assert_eq!(detail["summary"]["outcome"], "completed");
        assert_eq!(detail["steps"].as_array().unwrap().len(), 1);
        let captures = provider.captured_requests();
        assert_eq!(captures.len(), 1, "不应产生额外的引导请求");
        let expected_open = support::context_open_at(
            "cli",
            &detail["accepted_at"],
            5 * 60 + 45,
            "Asia/Kathmandu",
            "client",
        );
        assert_eq!(
            captures[0].raw["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["content"],
            format!("{expected_open}\nfirst real input\n</lattice-context>")
        );
        evidence.record_captures(captures);
        provider.shutdown(spec.step_timeout()).unwrap();
        support::record_session(
            &send,
            &mut evidence,
            sid,
            serde_json::json!({"prompt":"first real input","reply":"answer","agent":"reader","provider_requests":1}),
        );
    }));
    support::finish_recorded(evidence, checked);
}

mod support;

#[cfg(feature = "fake-tools")]
fn cli_json(
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
    args: &[&str],
) -> Value {
    let out = support::cli(world, spec, args);
    evidence.record_command(format!("执行 JSON 命令（{}）", args.join(" ")), &out);
    assert!(out.is_clean_exit(0), "{}", out.summary());
    serde_json::from_slice(&out.stdout).unwrap()
}

/// 经公开视图读取当前路径上的对话：当前位置与开头给出的条目（不超过最近 10 轮）。
#[cfg(feature = "fake-tools")]
fn current_history(world: &ScenarioWorld, spec: &ScenarioSpec, sid: &str) -> Value {
    let mut watcher = support::Watcher::open(world, spec.step_timeout(), sid);
    let view = watcher.initial();
    serde_json::json!({
        "position": view.head.as_ref().unwrap().position,
        "entries": view.raw_entries(),
    })
}

#[cfg(feature = "fake-tools")]
#[test]
fn multi_step_two_agent_tree_rewind_preserves_files_and_old_turn() {
    use serde_json::json;
    let (world, spec) = support::direct_world("tree-two-agents", "alpha", "");
    world.set_env("LATTICE_TEST_TOOLS", "write_marker");
    world.budget(&spec);
    world.start_daemon().expect("显式启动带测试工具的后台");
    let model = ProviderFixture::chat_completions("beta")
        .model_ref()
        .unwrap();
    world
        .write_project_file(
            ".lattice/agents/beta/agent.toml",
            &format!(
                "schema_version = 1\n[agent]\nname = \"beta\"\nmodel = \"{model}\"\n[prompt]\nsystem = \"Beta isolated prompt.\"\n"
            ),
        )
        .unwrap();
    let kept_path = world.project_dir().join("kept.txt").display().to_string();
    let cancelled_path = world
        .project_dir()
        .join("cancelled.txt")
        .display()
        .to_string();
    let create_args = serde_json::to_string(&json!({
        "action": "append_marker",
        "path": kept_path,
        "line": "kept\n",
    }))
    .unwrap();
    let cancel_args = serde_json::to_string(&json!({
        "action": "append_marker",
        "path": cancelled_path,
        "line": "survives cancel\n",
    }))
    .unwrap();
    let mut server = support::wire_fake_llm(
        &world,
        "alpha",
        support::sequence(vec![
            support::tool_call("create", "write_marker", &create_args),
            SseScript::plain("old final"),
            SseScript::plain("beta fork"),
            SseScript::plain("beta inherited root"),
            SseScript::plain("beta root"),
        ]),
    );
    let driver = support::driver();
    let send = SessionSendDriver::new(&driver, &world, &spec, "alpha");
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let first = send.send("original").unwrap();
        evidence.record_command("首轮多步工具调用发送", &first.command);
        support::assert_clean_send(&first).unwrap();
        assert!(first.command.is_clean_exit(0));
        let sid = send.session_id().unwrap();
        let tid = first.accepted_turn_id().unwrap();
        let original = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "turn", tid],
        );
        assert_eq!(original["steps"].as_array().unwrap().len(), 2);
        assert_eq!(original["steps"][0]["end"], json!({"end":"continue"}));
        for step in original["steps"].as_array().unwrap() {
            assert_eq!(
                step["attempts"][0]["origin"],
                json!({"protocol":"chat-completions","provider_id":"local"})
            );
        }
        let original_history = current_history(&world, &spec, sid);
        assert_eq!(original_history["position"], 3);
        let (mut beta, gate) = support::wire_gated_fake_llm(
            &world,
            "beta",
            support::sequence(vec![
                support::tool_call("beta-create", "write_marker", &cancel_args),
                SseScript::plain("must not arrive"),
            ]),
        );
        let running = driver
            .start(
                &world,
                &lattice_system_harness::LatticeCommand {
                    args: [
                        "--json",
                        "session",
                        "send",
                        "beta mutation then cancel",
                        "--session",
                        sid,
                        "--agent",
                        "beta",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                    timeout: Some(world.budget(&spec).cap_timeout(spec.step_timeout())),
                },
            )
            .unwrap();
        gate.wait_until_stalled(1, spec.step_timeout()).unwrap();
        gate.release_next(spec.step_timeout()).unwrap();
        gate.wait_until_stalled(2, spec.step_timeout()).unwrap();
        // 身份由 CLI 生成；会话日志给出正在执行的那一轮。
        let beta_turn = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        )["unclosed_turn"]
            .as_str()
            .unwrap()
            .to_owned();
        let beta_turn = beta_turn.as_str();
        let beta_running = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "turn", beta_turn],
        );
        assert_eq!(beta_running["steps"][0]["slots"][0]["outcome"], "succeeded");
        assert_eq!(
            std::fs::read_to_string(world.project_dir().join("cancelled.txt")).unwrap(),
            "survives cancel\n"
        );
        let busy = support::cli(&world, &spec, &["--json", "session", "rewind", sid, "2"]);
        evidence.record_command("beta 占有方执行期间尝试回退", &busy);
        assert!(busy.is_clean_exit(1));
        assert_eq!(
            serde_json::from_slice::<Value>(&busy.stdout).unwrap()["kind"],
            "busy"
        );
        let cancel = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "cancel", sid],
        );
        assert_eq!(
            lattice_system_harness::parse_record(&cancel).unwrap(),
            lattice_system_harness::SendRecord::Cancel(
                lattice_system_harness::CancelRecord::Reply {
                    session_id: Some(sid.to_owned()),
                    turn_id: beta_turn.to_owned(),
                    status: lattice_system_harness::CancelStatus::Taken,
                    owned: Some(true),
                    error: None,
                }
            )
        );
        let cancelled = running.wait(None).unwrap();
        evidence.record_command("beta 在产生真实文件改动后被取消", &cancelled);
        assert!(cancelled.is_clean_exit(2), "{}", cancelled.summary());
        support::parse_send_stdout(&cancelled.stdout, cancelled.exit_code());
        let beta_closed = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "turn", beta_turn],
        );
        assert_eq!(beta_closed["summary"]["outcome"], "cancelled");
        assert_eq!(beta_closed["summary"]["notice"]["level"], "info");
        assert_eq!(beta_closed["steps"][0], beta_running["steps"][0]);
        assert_eq!(
            beta_closed["steps"][1]["end"],
            json!({"end":"stop","cause":{"cause":"cancelled"}})
        );
        let beta_requests = beta.captured_requests();
        assert_eq!(beta_requests.len(), 2);
        for request in &beta_requests {
            assert_eq!(request.raw["model"], "beta");
            assert_eq!(
                request.raw["messages"][0],
                json!({"role":"system","content":"Beta isolated prompt."})
            );
        }
        evidence.record_captures(beta_requests.clone());
        beta.shutdown(spec.step_timeout()).unwrap();
        world
            .wire_provider(
                ProviderFixture::chat_completions("alpha"),
                &server,
                FAKE_API_KEY,
            )
            .unwrap();
        let before = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(before["nodes"].as_array().unwrap().len(), 7);
        assert_eq!(before["current_agent"], "beta");
        let invalid = support::cli(&world, &spec, &["--json", "session", "rewind", sid, "999"]);
        evidence.record_command("拒绝回退到不存在的节点", &invalid);
        assert!(invalid.is_clean_exit(2));
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "log", sid]
            ),
            before
        );
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "rewind", sid, "2"]
            )["current"],
            2
        );
        let fork_history = current_history(&world, &spec, sid);
        assert_eq!(fork_history["position"], 2);
        assert_eq!(
            fork_history["entries"],
            json!(&original_history["entries"].as_array().unwrap()[..2])
        );
        let fork = support::cli(
            &world,
            &spec,
            &["--json", "session", "send", "fork", "--session", sid],
        );
        evidence.record_command("分叉轮次沿用最新 beta 智能体副本", &fork);
        assert!(fork.is_clean_exit(0), "{}", fork.summary());
        support::parse_send_stdout(&fork.stdout, fork.exit_code());
        let tree = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(tree["nodes"].as_array().unwrap().len(), 9);
        assert_eq!(tree["nodes"][7]["node"]["id"], 7);
        assert_eq!(tree["nodes"][7]["node"]["parent"], 2);
        assert_eq!(tree["current_agent"], "beta");
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", tid]
            ),
            original
        );
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", beta_turn]
            ),
            beta_closed
        );
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "rewind", sid, "3"]
            )["current"],
            3
        );
        let returned = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(returned["current_agent"], "beta");
        assert_eq!(returned["nodes"].as_array().unwrap().len(), 9);
        assert_eq!(current_history(&world, &spec, sid), original_history);
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "rewind", sid, "0"]
            )["current"],
            0
        );
        let root_history = current_history(&world, &spec, sid);
        assert_eq!(root_history["entries"], json!([]));
        assert_eq!(root_history["position"], 0);
        let at_root = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(at_root["current_agent"], "beta");
        let inherited = support::cli(
            &world,
            &spec,
            &["--json", "session", "send", "no agent", "--session", sid],
        );
        evidence.record_command("根位点轮次沿用 beta 智能体副本", &inherited);
        assert!(inherited.is_clean_exit(0), "{}", inherited.summary());
        let inherited = support::parse_send_stdout(&inherited.stdout, inherited.exit_code());
        assert_eq!(inherited.heads().last().unwrap().agent, "beta");
        assert_eq!(server.captured_requests().len(), 4);
        cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "rewind", sid, "0"],
        );
        let root = support::cli(
            &world,
            &spec,
            &[
                "--json",
                "session",
                "send",
                "root input",
                "--session",
                sid,
                "--agent",
                "beta",
            ],
        );
        evidence.record_command("beta 在根位点重写首条消息", &root);
        assert!(root.is_clean_exit(0));
        support::parse_send_stdout(&root.stdout, root.exit_code());
        let after = cli_json(
            &world,
            &spec,
            &mut evidence,
            &["--json", "session", "log", sid],
        );
        assert_eq!(after["nodes"].as_array().unwrap().len(), 13);
        assert_eq!(after["nodes"][11]["node"]["id"], 11);
        assert_eq!(after["nodes"][11]["node"]["parent"], 0);
        assert_eq!(after["session"]["current"], 12);
        assert_eq!(after["current_agent"], "beta");
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", tid]
            ),
            original
        );
        assert_eq!(
            cli_json(
                &world,
                &spec,
                &mut evidence,
                &["--json", "session", "turn", beta_turn]
            ),
            beta_closed
        );
        assert_eq!(
            std::fs::read_to_string(world.project_dir().join("kept.txt")).unwrap(),
            "kept\n"
        );
        assert_eq!(
            std::fs::read_to_string(world.project_dir().join("cancelled.txt")).unwrap(),
            "survives cancel\n"
        );
        let captures = server.captured_requests();
        let mut all_captures = captures[..2].to_vec();
        all_captures.extend(beta_requests);
        all_captures.extend_from_slice(&captures[2..]);
        evidence.record_captures(all_captures);
        assert_eq!(captures.len(), 5);
        assert_eq!(captures[2].raw["model"], "beta");
        assert_eq!(captures[3].raw["model"], "beta");
        // 固定夹具的规定投影：来源是公开历史；不导入产品投影器，也不拿上一次请求作参照。
        let step_entry = &fork_history["entries"][1];
        let call = &step_entry["reply"]["assistant"]["parts"][0]["semantic"]["tool_call"]["call"];
        assert_eq!(call["provider_call_id"], "create");
        assert_eq!(call["name"], "write_marker");
        assert_eq!(
            call["arguments"],
            json!({"action":"append_marker","line":"kept\n","path":kept_path})
        );
        let tool_value = &step_entry["reply"]["results"][0]["payload"]["payload"]["value"];
        assert_eq!(tool_value, &json!({"appended":true}));
        let first_entry = &fork_history["entries"][0];
        let first_text = first_entry["input"]["message"]["parts"][0]["semantic"]["text"]["text"]
            .as_str()
            .unwrap();
        let mut fork_view = support::Watcher::open(&world, spec.step_timeout(), sid);
        let fork_entries = &fork_view.initial().entries;
        let fork_input_entry = fork_entries
            .values()
            .rfind(|e| e.is_input())
            .expect("分叉视图应含最新输入");
        let first_open = {
            let tz = &first_entry["timezone"];
            assert_eq!(tz["source"], "client");
            let raw_msgs = captures[2].raw["messages"].as_array().unwrap();
            let line = raw_msgs[1]["content"]
                .as_str()
                .unwrap()
                .lines()
                .next()
                .unwrap();
            assert_eq!(
                support::context_body(raw_msgs[1]["content"].as_str().unwrap(), "cli"),
                first_text
            );
            line.to_owned()
        };
        let fork_open = {
            assert_eq!(fork_input_entry.raw["timezone"]["source"], "client");
            let raw_msgs = captures[2].raw["messages"].as_array().unwrap();
            let line = raw_msgs[4]["content"]
                .as_str()
                .unwrap()
                .lines()
                .next()
                .unwrap();
            assert_eq!(
                support::context_body(raw_msgs[4]["content"].as_str().unwrap(), "cli"),
                "fork"
            );
            line.to_owned()
        };
        let expected = json!([
            {"role":"system","content":"Beta isolated prompt."},
            {"role":"user","content":format!("{first_open}\n{first_text}\n</lattice-context>")},
            {"role":"assistant","content":null,"tool_calls":[{"id":"create","type":"function","function":{
                "name":"write_marker","arguments":serde_json::to_string(&call["arguments"]).unwrap()}}]},
            {"role":"tool","tool_call_id":"create","content":serde_json::to_string(tool_value).unwrap()},
            {"role":"user","content":format!("{fork_open}\nfork\n</lattice-context>")},
        ]);
        assert_eq!(captures[2].raw["messages"], expected);
        let root_msgs = captures[4].raw["messages"].as_array().unwrap();
        assert_eq!(root_msgs.len(), 2);
        assert_eq!(
            root_msgs[0],
            json!({"role":"system","content":"Beta isolated prompt."})
        );
        assert_eq!(root_msgs[1]["role"], "user");
        assert_eq!(
            support::context_body(root_msgs[1]["content"].as_str().unwrap(), "cli"),
            "root input"
        );
        for request in &captures {
            let tools = request.raw["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["function"]["name"], "write_marker");
            assert_eq!(
                tools[0]["function"]["parameters"],
                json!({"type":"object","additionalProperties":true})
            );
        }
        for args in [
            vec!["session", "log", sid],
            vec!["session", "turn", tid],
            vec!["--json", "session", "list"],
        ] {
            let out = support::cli(&world, &spec, &args);
            evidence.record_command(format!("执行查询命令（{}）", args.join(" ")), &out);
            assert!(out.is_clean_exit(0), "{}", out.summary());
        }
        evidence
            .record_json("history-before-fork", &fork_history)
            .unwrap();
        evidence
            .record_json("expected-fork-projection", &expected)
            .unwrap();
        evidence.record_json("state-summary", &json!({"original":original,"cancelled":beta_closed,"tree":after,
            "state_root":world.session_store_dir().parent(),"daemon_pids":world.daemon_pids().unwrap(),
            "files":(["kept.txt","cancelled.txt"].map(|path| json!({"path":path,"blake3":blake3::hash(&std::fs::read(world.project_dir().join(path)).unwrap()).to_hex().to_string()}))),
            "provider_requests":7,"script":"alpha append_marker kept.txt then final; beta append_marker cancelled.txt then cancel at request2; beta fork; beta inherited root; beta explicit root"})).unwrap();
        server.shutdown(spec.step_timeout()).unwrap();
    }));
    support::finish_recorded(evidence, result);
}

#[test]
fn legacy_stores_are_refused_before_any_new_database_or_request() {
    fn inventory(root: &std::path::Path) -> std::collections::BTreeMap<String, String> {
        fn visit(
            root: &std::path::Path,
            path: &std::path::Path,
            entries: &mut std::collections::BTreeMap<String, String>,
        ) {
            for entry in std::fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if entry.file_type().unwrap().is_dir() {
                    entries.insert(relative, "directory".into());
                    visit(root, &path, entries);
                } else {
                    entries.insert(
                        relative,
                        blake3::hash(&std::fs::read(&path).unwrap())
                            .to_hex()
                            .to_string(),
                    );
                }
            }
        }
        let mut entries = std::collections::BTreeMap::new();
        visit(root, root, &mut entries);
        entries
    }
    let session = "sessions.git";
    let invocation =
        "projects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/invocations.git";
    for relatives in [vec![session], vec![invocation], vec![session, invocation]] {
        let (world, spec) = support::direct_world("legacy-store-refusal", "reader", "");
        world.budget(&spec);
        world.start_daemon().expect("显式启动后台");
        let mut server =
            support::wire_fake_llm(&world, "reader", SseScript::plain("must not dispatch"));
        let mut legacies: Vec<_> = relatives
            .iter()
            .map(|relative| world.session_store_dir().join(relative))
            .collect();
        legacies.sort();
        for legacy in &legacies {
            std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            gix::init_bare(legacy).unwrap();
        }
        let before: Vec<_> = legacies.iter().map(|path| inventory(path)).collect();
        let mut evidence = support::evidence(&world, &spec);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for args in [
                vec!["--json", "session", "send", "input", "--agent", "reader"],
                vec!["--json", "session", "list"],
            ] {
                let out = support::cli(&world, &spec, &args);
                evidence.record_command(format!("旧版存储拒绝检查（{}）", args.join(" ")), &out);
                assert!(out.is_clean_exit(1), "{}", out.summary());
                assert!(out.stderr.is_empty());
                let records: Vec<Value> = std::str::from_utf8(&out.stdout)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                // 提交被后台拒绝时，`sending` 之后只有一条 `rejected` 回执，错误在其中；
                // 其余命令不是提交，输出 `error` 记录。
                let error = if args[1] == "session" && args[2] == "send" {
                    let sent = support::parse_send_stdout(&out.stdout, out.exit_code());
                    assert!(sent.rejection().is_some(), "{:?}", sent.type_sequence());
                    &records[1]["error"]
                } else {
                    records.last().unwrap()
                };
                assert_eq!(error["kind"], "store_unavailable");
                assert_eq!(error["store"]["type"], "legacy_stores");
                assert_eq!(error["store"]["paths"], serde_json::json!(legacies));
                assert!(server.captured_requests().is_empty());
                assert!(!world.session_store_dir().join("lattice.redb").exists());
                assert_eq!(
                    legacies
                        .iter()
                        .map(|path| inventory(path))
                        .collect::<Vec<_>>(),
                    before
                );
            }
            evidence.record_json("state-summary", &serde_json::json!({
                "legacy_paths":legacies,"before":before,"after":legacies.iter().map(|p| inventory(p)).collect::<Vec<_>>(),
                "provider_requests":0,"database_created":false,"state_root":world.session_store_dir().parent(),
                "log_turn":"not applicable: no Session was accepted", "script":"plain must not dispatch"
            })).unwrap();
            evidence.record_captures(server.captured_requests());
            server.shutdown(spec.step_timeout()).unwrap();
        }));
        support::finish_recorded(evidence, result);
    }

    // 同时验证 v10 旧格式 `lattice.redb` 被拒绝且不初始化/改写领域记录、不派发 provider 请求。
    let (world, spec) = support::direct_world("legacy-v10-store-refusal", "reader", "");
    world.budget(&spec);
    world.start_daemon().expect("显式启动后台");
    let mut server =
        support::wire_fake_llm(&world, "reader", SseScript::plain("must not dispatch"));
    let db_path = world.session_store_dir().join("lattice.redb");
    support::write_meta_only_store(&db_path, 10).unwrap();
    let canonical_db = std::fs::canonicalize(&db_path).unwrap();
    let before_redb = support::snapshot_redb_meta(&db_path).unwrap();
    assert_eq!(before_redb.0, vec!["meta".to_owned()]);
    let mut evidence = support::evidence(&world, &spec);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for args in [
            vec!["--json", "session", "send", "input", "--agent", "reader"],
            vec!["--json", "session", "list"],
        ] {
            let out = support::cli(&world, &spec, &args);
            evidence.record_command(format!("v10 旧库拒绝检查（{}）", args.join(" ")), &out);
            assert!(out.is_clean_exit(1), "{}", out.summary());
            assert!(out.stderr.is_empty());
            let records: Vec<Value> = std::str::from_utf8(&out.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let error = if args[1] == "session" && args[2] == "send" {
                let sent = support::parse_send_stdout(&out.stdout, out.exit_code());
                assert!(sent.rejection().is_some(), "{:?}", sent.type_sequence());
                &records[1]["error"]
            } else {
                records.last().unwrap()
            };
            assert_eq!(error["kind"], "store_unavailable", "{error}");
            assert_eq!(error["store"]["type"], "unsupported_version", "{error}");
            assert_eq!(error["store"]["found"], 10, "{error}");
            assert_eq!(error["store"]["supported"], 14, "{error}");
            assert_eq!(
                error["store"]["path"],
                serde_json::json!(canonical_db),
                "{error}"
            );
            assert!(server.captured_requests().is_empty());
            // 后台回复 `configure(New)` 后仍会异步清理过期草稿，清理时打开会话库并持有文件锁。
            // 重启时的 `daemon stop` 排空会等清理结束；新后台要到用到会话库的请求才打开库。
            world.restart_daemon().expect("重启场景后台");
            assert_eq!(
                support::snapshot_redb_meta(&db_path).unwrap(),
                before_redb,
                "拒绝旧版库不得新建表或改写原库领域记录"
            );
        }
        evidence
            .record_json(
                "state-summary",
                &serde_json::json!({
                    "v10_db_path": canonical_db,
                    "tables_after": support::snapshot_redb_meta(&db_path).unwrap().0,
                    "provider_requests": 0,
                    "log_turn": "not applicable: v10 store rejected before acceptance",
                }),
            )
            .unwrap();
        evidence.record_captures(server.captured_requests());
        server.shutdown(spec.step_timeout()).unwrap();
    }));
    support::finish_recorded(evidence, result);
}

/// 黑盒 IPC 端到端验证 `feed`、`context_op`、`inspect`、`trigger`、`expected_position` 冲突与 `Watcher` 实时推送。
#[test]
fn ipc_context_feed_op_inspect_trigger_and_expected_position_end_to_end() {
    use serde_json::json;
    use std::time::Instant;
    const SESSION: &str = "33333333333343338333333333333333";
    const TRIGGER_TURN: &str = "44444444-4444-4444-8444-000000000001";
    const STALE_TRIGGER_TURN: &str = "44444444-4444-4444-8444-000000000002";
    const STALE_SUBMIT_TURN: &str = "44444444-4444-4444-8444-000000000003";

    let (world, spec) = support::direct_world("ipc-context-ops", "reader", "");
    world.set_env("TZ", "Invalid/NoSuchZone");
    let budget = world.budget(&spec);
    let wait = || budget.cap_timeout(spec.step_timeout());
    let mut evidence = support::evidence(&world, &spec);

    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        world.start_daemon().expect("显式启动后台");
        let (mut server, gate) =
            support::wire_gated_fake_llm(&world, "reader", SseScript::plain("triggered reply"));

        // 1. 通过 configure 创建草稿会话，并用 Watcher 订阅验证初始窗口头 `has_older: Some(false)`。
        let configured = support::ipc(
            &world,
            wait(),
            support::configure_request(&world, json!({"new": SESSION}), Some("reader"), None, None),
        );
        assert_eq!(configured["response"], "configure", "{configured}");
        let mut watcher = support::Watcher::open(&world, wait(), SESSION);
        let initial_head = watcher.initial().head.clone().expect("初始会话头");
        assert_eq!(initial_head.position, 0);
        assert_eq!(initial_head.has_older, Some(false));

        // 2. 连续执行两次 `feed`（跨渠道），验证 `Watcher` 实时推送两条 `Input` 条目。
        let feed1 = support::ipc(
            &world,
            wait(),
            support::feed_request(&world, SESSION, "cli", "first omitted note", Some(0)),
        );
        assert_eq!(feed1["response"], "feed", "{feed1}");
        assert_eq!(feed1["value"]["node"], 1);
        let feed2 = support::ipc(
            &world,
            wait(),
            support::feed_request(&world, SESSION, "im", "original draft", Some(1)),
        );
        assert_eq!(feed2["response"], "feed", "{feed2}");
        assert_eq!(feed2["value"]["node"], 2);
        watcher.until(Instant::now() + wait(), "收到两次 feed 推送", |view| {
            view.head.as_ref().is_some_and(|head| head.position == 2)
                && view.entries.contains_key(&1)
                && view.entries.contains_key(&2)
        });
        assert!(watcher.view.entries[&1].is_input());
        assert!(watcher.view.entries[&2].is_input());

        // 3. `inspect` 检查当前位点与历史位点 `@1`。
        let inspect_pos1 = support::ipc(&world, wait(), support::inspect_request(SESSION, Some(1)));
        assert_eq!(inspect_pos1["response"], "inspect", "{inspect_pos1}");
        assert_eq!(inspect_pos1["value"]["position"], 1);
        assert_eq!(
            inspect_pos1["value"]["inspection"]["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // 4. `context_op` 省略节点 1 并替换节点 2 正文，验证 `Watcher` 实时收到 `ContextOp` 且 `inspect` 生效。
        let op_reply = support::ipc(
            &world,
            wait(),
            support::context_op_request(
                &world,
                SESSION,
                json!({
                    "channel": "cli",
                    "edits": [
                        {"kind": "omit_node", "node": 1},
                        {
                            "kind": "replace_input",
                            "node": 2,
                            "message": {
                                "role": "user",
                                "parts": [{"semantic": {"text": {"text": "rewritten prompt"}}}]
                            }
                        }
                    ]
                }),
                Vec::new(),
                Some(2),
            ),
        );
        assert_eq!(op_reply["response"], "context_op", "{op_reply}");
        assert_eq!(op_reply["value"]["node"], 3);
        watcher.until(Instant::now() + wait(), "收到 context_op 推送", |view| {
            view.head.as_ref().is_some_and(|head| head.position == 3)
                && view.entries.get(&3).is_some_and(|e| e.is_context_op())
        });
        let inspect_after_op =
            support::ipc(&world, wait(), support::inspect_request(SESSION, None));
        assert_eq!(
            inspect_after_op["response"], "inspect",
            "{inspect_after_op}"
        );
        assert_eq!(inspect_after_op["value"]["position"], 3);
        assert_eq!(
            inspect_after_op["value"]["inspection"]["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            inspect_after_op["value"]["inspection"]["operated_nodes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // 5. 四类写操作携带过期 `expected_position` 均返回 `Conflict(position_changed)` 且不推进位点。
        let stale_feed = support::ipc(
            &world,
            wait(),
            support::feed_request(&world, SESSION, "cli", "stale feed", Some(2)),
        );
        assert_eq!(stale_feed["response"], "error", "{stale_feed}");
        assert_eq!(stale_feed["value"]["kind"], "conflict", "{stale_feed}");
        assert_eq!(
            stale_feed["value"]["conflict"], "position_changed",
            "{stale_feed}"
        );
        let stale_op = support::ipc(
            &world,
            wait(),
            support::context_op_request(
                &world,
                SESSION,
                json!({"channel": "cli", "edits": [{"kind": "omit_node", "node": 2}]}),
                Vec::new(),
                Some(2),
            ),
        );
        assert_eq!(
            stale_op["value"]["conflict"], "position_changed",
            "{stale_op}"
        );
        let stale_trigger = support::ipc(
            &world,
            wait(),
            support::trigger_request(&world, STALE_TRIGGER_TURN, SESSION, "cli", None, Some(2)),
        );
        assert_eq!(
            stale_trigger["value"]["conflict"], "position_changed",
            "{stale_trigger}"
        );
        let mut stale_submit_req =
            support::submit_request(&world, STALE_SUBMIT_TURN, SESSION, "stale submit");
        stale_submit_req["request"]["expected_position"] = json!(2);
        let stale_submit = support::ipc(&world, wait(), stale_submit_req);
        assert_eq!(
            stale_submit["value"]["conflict"], "position_changed",
            "{stale_submit}"
        );

        // 6. 携带正确 `expected_position: Some(3)` 发起独立 `trigger`，并在模型请求悬停期间验证并发只读 `inspect` 不阻塞。
        let triggered = support::ipc(
            &world,
            wait(),
            support::trigger_request(&world, TRIGGER_TURN, SESSION, "cli", None, Some(3)),
        );
        assert_eq!(triggered["response"], "acceptance", "{triggered}");
        assert_eq!(triggered["value"]["acceptance"], "accepted", "{triggered}");
        assert_eq!(triggered["value"]["turn"]["start_node"], 4);
        assert_eq!(triggered["value"]["turn"]["input_nodes"], json!([]));

        gate.wait_until_stalled(1, wait()).unwrap();
        let concurrent_inspect =
            support::ipc(&world, wait(), support::inspect_request(SESSION, None));
        assert_eq!(
            concurrent_inspect["response"], "inspect",
            "活跃 Turn 执行期间只读 inspect 必须直接成功：{concurrent_inspect}"
        );
        gate.release_next(wait()).unwrap();

        watcher.until(
            Instant::now() + wait(),
            "独立 trigger 轮次完成",
            |view| support::turn_closed(view, TRIGGER_TURN),
        );
        assert_eq!(
            watcher.view.entries[&4]
                .step()
                .unwrap()
                .agent_name
                .as_deref(),
            Some("reader")
        );

        let captures = server.captured_requests();
        assert_eq!(captures.len(), 1);
        let messages = captures[0].raw["messages"].as_array().unwrap();
        assert_eq!(
            messages.len(),
            2,
            "省略节点 1 后模型只应看到 system 与被替换后的节点 2：{messages:?}"
        );
        assert_eq!(messages[1]["role"], "user");
        let node2_raw = &watcher.view.entries[&2].raw;
        assert_eq!(
            node2_raw["timezone"],
            json!({"timezone": "UTC", "source": "fallback"}),
            "无客户端时区且宿主机时区无效时必须回退为 UTC fallback"
        );
        let expected_open2 =
            support::context_open_at("im", &node2_raw["accepted_at"], 0, "UTC", "fallback");
        assert_eq!(
            messages[1]["content"],
            format!("{expected_open2}\nrewritten prompt\n</lattice-context>"),
            "ReplaceInput 必须保留节点 2 原始接受时间与冻结时区"
        );
        evidence.record_captures(captures);
        server.shutdown(wait()).unwrap();
    }));
    support::finish_recorded(evidence, checked);
}
