// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

#![allow(dead_code)]

#[cfg(feature = "crash-barriers")]
pub(crate) mod crash;
use lattice_system_harness::{
    AssertError, CapturedRequest, CommandOutcome, EntryContent, FAKE_API_KEY, FakeLlmServer,
    HarnessIntervention, LatticeCommand, LatticeDaemonDriver, LatticeDriver, ProcessTermination,
    ProviderFixture, ReceiptResult, ResponseGate, ScenarioEvidence, ScenarioSpec, ScenarioWorld,
    SendExecution, SendOutcome, SendRecord, SlotOutcome, SseScript, Submit, ViewState,
    parse_record,
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

/// 将公开 JSON 中的 UTC 时间戳按给定分钟偏移独立换算为秒级 `<lattice-context>` 开标签。
pub(crate) fn context_open_at(
    channel: &str,
    utc_value: &Value,
    offset_minutes: i64,
    timezone: &str,
    source: &str,
) -> String {
    let raw = utc_value.as_str().expect("公开记录中的时间必须为字符串");
    assert!(
        raw.ends_with('Z') && raw.len() >= 20,
        "无效的 UTC 时间：{raw}"
    );
    let head = &raw[..19];
    let year: i64 = head[0..4].parse().expect("年份");
    let month: u32 = head[5..7].parse().expect("月份");
    let day: u32 = head[8..10].parse().expect("日期");
    let hour: i64 = head[11..13].parse().expect("小时");
    let min: i64 = head[14..16].parse().expect("分钟");
    let sec: i64 = head[17..19].parse().expect("秒");

    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let local_secs = days * 86_400 + hour * 3_600 + min * 60 + sec + offset_minutes * 60;
    let local_days = local_secs.div_euclid(86_400);
    let rem = local_secs.rem_euclid(86_400);
    let lh = rem / 3_600;
    let lm = (rem % 3_600) / 60;
    let ls = rem % 60;

    let z = local_days + 719_468;
    let l_era = z.div_euclid(146_097);
    let l_doe = z.rem_euclid(146_097);
    let l_yoe = (l_doe - l_doe / 1_460 + l_doe / 36_524 - l_doe / 146_096) / 365;
    let l_y = l_yoe + l_era * 400;
    let l_doy = l_doe - (365 * l_yoe + l_yoe / 4 - l_yoe / 100);
    let mp = (5 * l_doy + 2) / 153;
    let ld = l_doy - (153 * mp + 2) / 5 + 1;
    let lm_month = if mp < 10 { mp + 3 } else { mp - 9 };
    let l_year = l_y + i64::from(lm_month <= 2);

    let accepted_at = if timezone == "UTC" && offset_minutes == 0 {
        format!("{l_year:04}-{lm_month:02}-{ld:02}T{lh:02}:{lm:02}:{ls:02}Z")
    } else {
        let sign = if offset_minutes >= 0 { '+' } else { '-' };
        let abs = offset_minutes.abs();
        format!(
            "{l_year:04}-{lm_month:02}-{ld:02}T{lh:02}:{lm:02}:{ls:02}{sign}{:02}:{:02}",
            abs / 60,
            abs % 60
        )
    };
    format!(
        "<lattice-context channel=\"{channel}\" accepted_at=\"{accepted_at}\" timezone=\"{timezone}\" timezone_source=\"{source}\">"
    )
}

/// 严格校验 `<lattice-context>` 的渠道、RFC 3339 秒级时间戳、时区与来源属性，并返回包裹的正文。
pub(crate) fn context_body<'a>(text: &'a str, channel: &str) -> &'a str {
    let prefix = format!("<lattice-context channel=\"{channel}\" accepted_at=\"");
    let rest = text
        .strip_prefix(&prefix)
        .unwrap_or_else(|| panic!("用户消息缺少渠道和接受时间前缀 `{prefix}`：{text}"));
    let (open_attrs, body) = rest
        .split_once("\">\n")
        .unwrap_or_else(|| panic!("用户消息缺少开标签闭合换行：{text}"));
    let (at, tz_rest) = open_attrs
        .split_once("\" timezone=\"")
        .unwrap_or_else(|| panic!("用户消息缺少 timezone 属性：{open_attrs}"));
    assert!(
        (at.len() == 20 && at.ends_with('Z')) || at.len() == 25,
        "accepted_at 必须为秒级 RFC 3339 时间：{at}"
    );
    assert!(
        at.parse::<toml::value::Datetime>().is_ok(),
        "无效的 RFC 3339 时间：{at}"
    );
    let (tz, src) = tz_rest
        .split_once("\" timezone_source=\"")
        .unwrap_or_else(|| panic!("用户消息缺少 timezone_source 属性：{open_attrs}"));
    assert!(!tz.is_empty(), "timezone 不能为空");
    assert!(
        matches!(src, "user" | "client" | "host" | "fallback"),
        "未知的 timezone_source：{src}"
    );
    if src == "fallback" {
        assert!(
            tz == "UTC" && at.ends_with('Z'),
            "fallback 必须对应 UTC Z：{open_attrs}"
        );
    }
    body.strip_suffix("\n</lattice-context>")
        .unwrap_or_else(|| panic!("用户消息缺少闭合标签：{text}"))
}

pub(crate) fn write_meta_only_store(path: &Path, format_version: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let meta: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("meta");
    let db = redb::Database::create(path).map_err(|e| e.to_string())?;
    let tx = db.begin_write().map_err(|e| e.to_string())?;
    {
        let mut table = tx.open_table(meta).map_err(|e| e.to_string())?;
        let version = format_version.to_string();
        for (key, json) in [
            ("store_kind", br#""lattice-session""#.as_slice()),
            ("store_format_version", version.as_bytes()),
        ] {
            let mut bytes = format_version.to_be_bytes().to_vec();
            bytes.extend_from_slice(json);
            table
                .insert(key, bytes.as_slice())
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())
}

pub(crate) type RedbMetaSnapshot = (Vec<String>, Vec<(String, Vec<u8>)>);

pub(crate) fn snapshot_redb_meta(path: &Path) -> Result<RedbMetaSnapshot, String> {
    use redb::{ReadableDatabase, ReadableTable, TableHandle};
    let db = redb::ReadOnlyDatabase::open(path).map_err(|e| e.to_string())?;
    let tx = db.begin_read().map_err(|e| e.to_string())?;
    let mut tables: Vec<String> = tx
        .list_tables()
        .map_err(|e| e.to_string())?
        .map(|handle| handle.name().to_owned())
        .collect();
    tables.sort();
    let meta: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("meta");
    let table = tx.open_table(meta).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for entry in table.iter().map_err(|e| e.to_string())? {
        let (key, value) = entry.map_err(|e| e.to_string())?;
        rows.push((key.value().to_owned(), value.value().to_vec()));
    }
    Ok((tables, rows))
}

pub(crate) fn driver() -> LatticeDriver {
    LatticeDriver::from_env().expect("LATTICE_BIN 必须指向已构建的 lattice 二进制")
}

pub(crate) fn daemon_driver() -> LatticeDaemonDriver {
    LatticeDaemonDriver::from_env()
        .expect("LATTICE_DAEMON_BIN 必须指向已构建的 lattice-daemon 二进制")
}

/// 调用者先记录原始命令，再核验 JSON 提交回执，避免失败时丢失证据。
pub(crate) fn parse_send_stdout(stdout: &[u8], exit_code: Option<i32>) -> SendOutcome {
    let parsed = lattice_system_harness::parse_send_stdout(stdout, exit_code);
    assert_eq!(parsed.receipt_error, None);
    parsed
}

pub(crate) fn assert_clean_send(execution: &SendExecution) -> Result<(), AssertError> {
    if execution.clean_exit_code().is_none() {
        return Err(AssertError::StdoutMissing {
            expected: format!("session send 未干净退出：{}", execution.summary()),
        });
    }
    if !execution.malformed_lines.is_empty() {
        return Err(AssertError::StdoutMissing {
            expected: format!(
                "session send 输出了格式错误的 JSONL：{:?}",
                execution.malformed_lines
            ),
        });
    }
    Ok(())
}

/// 第一条记录写明身份，回执接受同一身份，结局属于这一轮，且输出只含这一轮的条目。
pub(crate) fn assert_accepted_and_closed(outcome: &SendOutcome) -> Result<(), AssertError> {
    require(
        outcome.receipt_error.is_none(),
        format!("提交回执非法：{:?}", outcome.receipt_error),
    )?;
    let Some(SendRecord::Submit(Submit::Sending {
        turn_id,
        session_id,
        ..
    })) = outcome.records.first()
    else {
        return require(false, "首条记录必须是 sending 阶段的提交回执");
    };
    require(
        outcome.accepted_turn_id() == Some(turn_id.as_str())
            && outcome.accepted_session_id() == Some(session_id.as_str()),
        "接受回执必须确认发送前写出的同一组身份",
    )?;
    require(
        outcome
            .closed_result()
            .is_some_and(|(sid, tid, _)| sid == session_id && tid == turn_id),
        "关闭结果必须归属本次提交的轮次",
    )?;
    let Some(ReceiptResult::Accepted { start_node, .. }) =
        outcome.receipt().map(|receipt| &receipt.result)
    else {
        return require(false, "接受回执必须为 Accepted");
    };
    // 单轮跟随（`session send`）只放行归属当前轮次的 `Step` 条目，不输出 `Input` / `ContextOp`；
    // 每条 `text` 的节点必须属于这一轮已接收到的步骤节点。
    let mut nodes = std::collections::BTreeSet::new();
    for record in &outcome.records {
        if let SendRecord::Entry(entry) = record {
            match &entry.content {
                EntryContent::Step(_) => {
                    require(
                        entry.turn_id.as_deref() == Some(turn_id.as_str()),
                        format!("步骤节点 {} 属于另一轮次", entry.node),
                    )?;
                }
                EntryContent::Input { .. } => {
                    return require(
                        false,
                        format!("单轮跟随的 session send 不应输出输入节点 {}", entry.node),
                    );
                }
                EntryContent::ContextOp { .. } => {
                    return require(
                        false,
                        format!("session send 不应输出上下文操作节点 {}", entry.node),
                    );
                }
            }
            nodes.insert(entry.node);
        }
    }
    require(
        nodes.contains(start_node),
        format!("session send 输出缺少本轮起始步骤节点 {start_node}"),
    )?;
    require(
        outcome.records.iter().all(|record| match record {
            SendRecord::Text(text) => nodes.contains(&text.node),
            _ => true,
        }),
        "session send --json 只能输出归属当前轮次的文本增量",
    )
}

/// CLI 输出中这一轮的 `TurnSummary` 与各 `Step` 详情（按 `node` 覆盖后的最新值），
/// 与 `session turn` 详情中同名字段同形，用于核验实时观察与重新打开看到的相同。
pub(crate) fn live_turn(outcome: &SendOutcome) -> Value {
    let entries = outcome.entries();
    json!({
        "summary": entries.iter().rev().find_map(|entry| entry.raw.get("summary")),
        "steps": entries.iter().filter(|entry| entry.step().is_some())
            .map(|entry| &entry.raw["step"]).collect::<Vec<_>>(),
    })
}

/// 实时条目与重新读取的 `session turn` 详情给出同一结局与同一组 `Step`。
pub(crate) fn same_turn(live: &Value, detail: &Value) -> bool {
    live["summary"] == detail["summary"] && live["steps"] == detail["steps"]
}

/// 提交被后台明确拒绝时的错误类别。
pub(crate) fn rejected_kind(outcome: &SendOutcome) -> Option<&str> {
    match &outcome.receipt()?.result {
        ReceiptResult::Rejected(error) => Some(error.kind.as_str()),
        _ => None,
    }
}

pub(crate) fn assert_forced_kill(outcome: &CommandOutcome) {
    assert_eq!(
        outcome.termination,
        Some(ProcessTermination::Signaled(libc::SIGKILL))
    );
    assert_eq!(outcome.interventions, vec![HarnessIntervention::ForcedKill]);
    assert!(outcome.cleanup.forced);
    assert!(outcome.cleanup.succeeded(), "{:?}", outcome.cleanup);
}

pub(crate) fn require(condition: bool, expected: impl Into<String>) -> Result<(), AssertError> {
    if condition {
        Ok(())
    } else {
        Err(AssertError::StdoutMissing {
            expected: expected.into(),
        })
    }
}

pub(crate) fn evidence(world: &ScenarioWorld, spec: &ScenarioSpec) -> ScenarioEvidence {
    ScenarioEvidence::new(world, &spec.name, [FAKE_API_KEY.to_string()]).expect("创建场景证据失败")
}

pub(crate) fn finish_scenario(
    mut evidence: ScenarioEvidence,
    commands: &[(&str, &CommandOutcome)],
    captures: Vec<CapturedRequest>,
    result: Result<(), AssertError>,
) {
    for (summary, outcome) in commands {
        evidence.record_command(*summary, outcome);
    }
    evidence.record_captures(captures);
    let primary = result.err().map(|error| error.to_string());
    evidence
        .finish_report(primary)
        .unwrap_or_else(|report| panic!("{report}"));
}

/// 复用 PTY 的公开读取采集，保留整棵树及其中每个 Turn 的详情。
pub(crate) fn record_session(
    session: &lattice_system_harness::SessionSendDriver<'_>,
    evidence: &mut ScenarioEvidence,
    sid: &str,
    parameters: Value,
) {
    let log = session
        .run_command(&["--json", "session", "log", sid])
        .unwrap();
    evidence.record_command("查询会话树（--json session log）", &log);
    assert!(log.is_clean_exit(0));
    let tree: Value = serde_json::from_slice(&log.stdout).unwrap();
    for args in [
        vec!["session", "log", sid],
        vec!["--json", "session", "list"],
    ] {
        let out = session.run_command(&args).unwrap();
        evidence.record_command(format!("执行命令（{}）", args.join(" ")), &out);
        assert!(out.is_clean_exit(0));
    }
    for node in tree["nodes"].as_array().unwrap() {
        if let Some(tid) = node["turn_start"]["turn_id"].as_str() {
            let args = ["--json", "session", "turn", tid];
            let out = session.run_command(&args).unwrap();
            evidence.record_command(format!("查询轮次详情（{}）", args.join(" ")), &out);
            assert!(out.is_clean_exit(0));
        }
    }
    evidence.record_json("state-summary", &tree).unwrap();
    evidence.record_json("parameters", &parameters).unwrap();
}

/// 失败时写入失败报告并触发 panic；成功时只排空场景后台，不写产物。
pub(crate) fn finish_recorded(evidence: ScenarioEvidence, result: std::thread::Result<()>) {
    let primary = result.err().map(|error| {
        error
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| error.downcast_ref::<&str>().map(|text| text.to_string()))
            .unwrap_or_else(|| "场景以非文本载荷触发了 panic".into())
    });
    evidence
        .finish_report(primary)
        .unwrap_or_else(|report| panic!("{report}"));
}
pub(crate) fn wire_fake_llm(
    world: &ScenarioWorld,
    agent: &str,
    script: SseScript,
) -> FakeLlmServer {
    let server = FakeLlmServer::start(script).expect("启动假模型服务失败");
    world
        .wire_provider(
            ProviderFixture::chat_completions(agent),
            &server,
            FAKE_API_KEY,
        )
        .expect("接入假 provider 配置失败");
    server
}

pub(crate) fn wire_gated_fake_llm(
    world: &ScenarioWorld,
    agent: &str,
    script: SseScript,
) -> (FakeLlmServer, ResponseGate) {
    let (server, gate) = FakeLlmServer::start_gated(script).expect("启动带门闩的假模型服务失败");
    world
        .wire_provider(
            ProviderFixture::chat_completions(agent),
            &server,
            FAKE_API_KEY,
        )
        .expect("接入带门闩的假 provider 配置失败");
    (server, gate)
}

pub(crate) fn direct_world(
    prefix: &str,
    agent: &str,
    extra_profile: &str,
) -> (ScenarioWorld, ScenarioSpec) {
    let spec = ScenarioSpec::direct_local(prefix);
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let model = ProviderFixture::chat_completions(agent)
        .model_ref()
        .unwrap();
    let toml = format!(
        "schema_version = 1\n\n\
         [agent]\nname = \"{agent}\"\nmodel = \"{model}\"\n\n\
         [prompt]\nsystem = \"You are a concise test agent.\"\n{extra_profile}"
    );
    world
        .write_project_file(&format!(".lattice/agents/{agent}/agent.toml"), &toml)
        .expect("写入 agent.toml 失败");
    world.init_git_project().expect("初始化 Git 项目失败");
    (world, spec)
}

pub(crate) fn last_tool_content(capture: &CapturedRequest) -> Option<String> {
    capture
        .raw
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
                .and_then(|message| message.get("content").and_then(Value::as_str))
                .map(str::to_string)
        })
}

pub(crate) fn tool_result_value(capture: &CapturedRequest) -> Option<Value> {
    let content = last_tool_content(capture)?;
    if content.starts_with('{') {
        serde_json::from_str(&content).ok()
    } else {
        None
    }
}

pub(crate) fn tool_ok(outcome: &SendOutcome, name: &str) -> bool {
    outcome
        .slots()
        .iter()
        .any(|slot| slot.method == name && slot.outcome == SlotOutcome::Succeeded)
}

pub(crate) fn tool_call(id: &str, name: &str, args: &str) -> SseScript {
    SseScript::ToolCall {
        call_id: id.into(),
        tool_name: name.into(),
        arguments_json: args.into(),
    }
}

pub(crate) fn sequence(scripts: Vec<SseScript>) -> SseScript {
    SseScript::Sequence { scripts }
}

pub(crate) fn cli(world: &ScenarioWorld, spec: &ScenarioSpec, args: &[&str]) -> CommandOutcome {
    driver()
        .run(
            world,
            &LatticeCommand {
                args: args.iter().map(|arg| arg.to_string()).collect(),
                timeout: Some(spec.step_timeout()),
            },
        )
        .expect("驱动 lattice 命令失败")
}

/// 与 `lattice_local::test_support::FRAME_MAGIC` 相同；测试框架不能依赖产品 crate，用同一版本号拼出帧魔数。
const PROTOCOL_VERSION: u8 = 75;
const FRAME_MAGIC: &[u8; 8] = &[b'L', b'T', b'L', b'O', b'C', b'A', b'L', PROTOCOL_VERSION];

/// 公开本地 IPC 的一条连接：请求写成一帧，回复按当前帧魔数重组为逻辑消息。
pub(crate) struct Wire {
    stream: UnixStream,
    message: u64,
    timeout: Duration,
}
impl Wire {
    pub(crate) fn connect(world: &ScenarioWorld, timeout: Duration, request: &Value) -> Self {
        let mut stream = UnixStream::connect(world.session_store_dir().join("local/api.sock"))
            .expect("连接本地 IPC 套接字失败");
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let body = serde_json::to_vec(request).unwrap();
        stream.write_all(FRAME_MAGIC).unwrap();
        stream
            .write_all(&(body.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&body).unwrap();
        Self {
            stream,
            message: 0,
            timeout,
        }
    }
    pub(crate) fn next(&mut self) -> Value {
        self.message(None)
    }
    /// `wait` 内没有新消息时返回 `None`；一旦开始收到就读完整条消息，不留半帧。
    pub(crate) fn next_within(&mut self, wait: Duration) -> Option<Value> {
        self.stream.set_read_timeout(Some(wait)).unwrap();
        let mut first = [0; 1];
        let read = self.stream.read(&mut first);
        self.stream.set_read_timeout(Some(self.timeout)).unwrap();
        match read {
            Ok(1) => Some(self.message(Some(first[0]))),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            other => panic!("读取本地 IPC 帧头失败：{other:?}"),
        }
    }
    /// 读一条逻辑消息；`first` 是已读出的帧头首字节。
    fn message(&mut self, mut first: Option<u8>) -> Value {
        let mut logical = String::new();
        loop {
            let mut header = [0; 12];
            let rest = match first.take() {
                Some(byte) => {
                    header[0] = byte;
                    &mut header[1..]
                }
                None => &mut header[..],
            };
            self.stream.read_exact(rest).expect("读取本地 IPC 帧头失败");
            assert_eq!(&header[..8], FRAME_MAGIC);
            let length = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
            assert!((1..=16 * 1024 * 1024).contains(&length));
            let mut bytes = vec![0; length];
            self.stream.read_exact(&mut bytes).unwrap();
            let frame: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(frame["message_id"], self.message);
            assert_eq!(frame["offset"], logical.len());
            logical.push_str(frame["json_fragment"].as_str().unwrap());
            if frame["complete"] == true {
                self.message += 1;
                return serde_json::from_str(&logical).unwrap();
            }
        }
    }
}

pub(crate) fn ipc(world: &ScenarioWorld, timeout: Duration, request: Value) -> Value {
    Wire::connect(world, timeout, &request).next()
}

pub(crate) fn path_bytes(path: &Path) -> &[u8] {
    std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())
}

/// `session` 写作 `{"new": S}` 或 `{"existing": S}`；创建会话与修改设置都走 `configure`。
pub(crate) fn configure_request(
    world: &ScenarioWorld,
    session: Value,
    agent: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Value {
    json!({"operation":"configure","request":{"session":session,
        "workspace":path_bytes(world.project_dir()),"agent":agent,"model":model,"effort":effort}})
}

/// 原始 `submit` 针对已有 `session_id` 提交 `1..=N` 条带渠道输入与可选基线。
pub(crate) fn submit_request(
    world: &ScenarioWorld,
    turn_id: &str,
    session_id: &str,
    input: &str,
) -> Value {
    json!({
        "operation": "submit",
        "request": {
            "turn_id": turn_id,
            "session": session_id,
            "workspace": path_bytes(world.project_dir()),
            "trigger_channel": "cli",
            "inputs": [{
                "channel": "cli",
                "parts": [{"kind": "text", "text": input}]
            }],
            "expected_settings": null,
            "expected_position": null
        }
    })
}

/// 原始 `feed`：只追加一条用户消息节点，不触发模型轮次。
pub(crate) fn feed_request(
    world: &ScenarioWorld,
    session_id: &str,
    channel: &str,
    input: &str,
    expected_position: Option<u64>,
) -> Value {
    json!({
        "operation": "feed",
        "request": {
            "session": session_id,
            "workspace": path_bytes(world.project_dir()),
            "channel": channel,
            "parts": [{"kind": "text", "text": input}],
            "expected_position": expected_position
        }
    })
}

/// 原始 `context_op`：追加一条上下文操作节点。
pub(crate) fn context_op_request(
    world: &ScenarioWorld,
    session_id: &str,
    op: Value,
    images: Vec<Value>,
    expected_position: Option<u64>,
) -> Value {
    json!({
        "operation": "context_op",
        "request": {
            "session": session_id,
            "workspace": path_bytes(world.project_dir()),
            "op": op,
            "images": images,
            "expected_position": expected_position
        }
    })
}

/// 原始 `trigger`：不写入新输入，直接基于已有上下文触发模型轮次。
pub(crate) fn trigger_request(
    world: &ScenarioWorld,
    turn_id: &str,
    session_id: &str,
    trigger_channel: &str,
    expected_settings: Option<&str>,
    expected_position: Option<u64>,
) -> Value {
    json!({
        "operation": "trigger",
        "request": {
            "turn_id": turn_id,
            "session": session_id,
            "workspace": path_bytes(world.project_dir()),
            "trigger_channel": trigger_channel,
            "expected_settings": expected_settings,
            "expected_position": expected_position
        }
    })
}

/// 原始 `inspect`：只读检查某位点上的有效上下文视图。
pub(crate) fn inspect_request(session_id: &str, position: Option<u64>) -> Value {
    json!({
        "operation": "inspect",
        "session_id": session_id,
        "position": position
    })
}

/// 按 `TurnId` 查询：已接受、在途，或 `not_found` 错误。
pub(crate) fn turn_lookup(world: &ScenarioWorld, timeout: Duration, turn_id: &str) -> Value {
    ipc(
        world,
        timeout,
        json!({"operation":"turn","turn_id":turn_id}),
    )
}

/// `history` 分页查询；成功时返回 `(entries, has_more)`，否则返回整条回复供场景断言错误。
pub(crate) fn history_page(
    world: &ScenarioWorld,
    timeout: Duration,
    session_id: &str,
    before: u64,
    turns: u32,
) -> Result<(Vec<Value>, bool), Value> {
    let response = ipc(
        world,
        timeout,
        json!({"operation":"history","session_id":session_id,"before":before,"turns":turns}),
    );
    match (
        response["value"]["entries"].as_array(),
        response["value"]["has_more"].as_bool(),
    ) {
        (Some(entries), Some(has_more)) if response["response"] == "history" => {
            Ok((entries.clone(), has_more))
        }
        _ => Err(response),
    }
}

/// `history` 查询；成功时返回条目数组，否则返回整条回复供场景断言错误。
pub(crate) fn history(
    world: &ScenarioWorld,
    timeout: Duration,
    session_id: &str,
    before: u64,
    turns: u32,
) -> Result<Vec<Value>, Value> {
    history_page(world, timeout, session_id, before, turns).map(|(entries, _)| entries)
}

/// 一个 `watch` 观察者：逐条读取 `view` 消息，维护它持有的视图并保留原始消息作证据。
pub(crate) struct Watcher {
    wire: Wire,
    pub(crate) view: ViewState,
    pub(crate) received: Vec<Value>,
}
impl Watcher {
    pub(crate) fn open(world: &ScenarioWorld, timeout: Duration, session_id: &str) -> Self {
        Self {
            wire: Wire::connect(
                world,
                timeout,
                &json!({"operation":"watch","session_id":session_id}),
            ),
            view: ViewState::default(),
            received: Vec::new(),
        }
    }
    /// 应用一条视图消息；同一节点不延续旧值或文字偏移不接续即失败。
    fn accept(&mut self, message: Value) -> SendRecord {
        assert_eq!(message["response"], "view", "{message}");
        let record = parse_record(&message["value"]).unwrap_or_else(|e| panic!("{e}: {message}"));
        self.view
            .apply(&record)
            .unwrap_or_else(|e| panic!("{e}: {message}"));
        self.received.push(message);
        record
    }
    /// 读完开头的会话头与最近几轮。开头这批条目之后没有结束标记，
    /// 以收到 `head.position` 对应的条目为准；整批受一个截止时间约束。
    pub(crate) fn initial(&mut self) -> &ViewState {
        let deadline = Instant::now() + self.wire.timeout;
        self.until(deadline, "初始会话头及其位点条目", |view| {
            view.head
                .as_ref()
                .is_some_and(|head| head.position == 0 || view.entries.contains_key(&head.position))
        })
    }
    /// 读到持有的视图满足条件为止；超过截止时间即失败，并报告等待的条件与最后持有的视图。
    pub(crate) fn until(
        &mut self,
        deadline: Instant,
        condition: &str,
        predicate: impl Fn(&ViewState) -> bool,
    ) -> &ViewState {
        while !predicate(&self.view) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match (!remaining.is_zero())
                .then(|| self.wire.next_within(remaining))
                .flatten()
            {
                Some(message) => {
                    self.accept(message);
                }
                None => {
                    let held = describe(&self.view);
                    panic!("`watch` 未在截止时间前满足条件（{condition}）；当前持有视图：{held}")
                }
            }
        }
        &self.view
    }
    /// 读完 `wait` 内到达的消息；可以没有消息，收到的每条仍须延续已持有的值。
    pub(crate) fn drain(&mut self, wait: Duration) -> &ViewState {
        while let Some(message) = self.wire.next_within(wait) {
            self.accept(message);
        }
        &self.view
    }
}

/// 超时报告用的视图摘要：会话头、各条目的阶段与结局、各尝试已收到的文字字节数。
fn describe(view: &ViewState) -> String {
    let entries: Vec<String> = view
        .entries
        .values()
        .map(|entry| {
            let node = entry.node;
            match &entry.content {
                EntryContent::Step(step) => {
                    let progress = &step.progress;
                    let outcome = step.summary.as_ref().map(|summary| summary.outcome);
                    format!("{node}:step {progress:?} summary={outcome:?}")
                }
                EntryContent::Input { .. } => format!("{node}:input"),
                EntryContent::ContextOp { .. } => format!("{node}:context_op"),
            }
        })
        .collect();
    let texts: Vec<String> = view
        .texts
        .iter()
        .map(|((node, attempt), segments)| {
            let bytes: usize = segments.iter().map(|segment| segment.text.len()).sum();
            format!("{node}/{attempt}:{bytes}B")
        })
        .collect();
    let head = &view.head;
    format!("head={head:?} entries={entries:?} texts={texts:?}")
}

/// 视图中这一轮的最后一个 `Step` 条目已带关闭的结局。
pub(crate) fn turn_closed(view: &ViewState, turn_id: &str) -> bool {
    view.entries.values().any(|entry| {
        entry.turn_id.as_deref() == Some(turn_id)
            && entry.step().is_some_and(|step| {
                step.summary
                    .as_ref()
                    .is_some_and(|summary| summary.progress.is_closed())
            })
    })
}

/// 经短生命周期 `tee` 子进程写出并设 `0755` 权限，避免多线程测试进程持有可写 fd 时，
/// 与同进程其他并发 `spawn` 撞出 Linux `ETXTBSY`。
pub(crate) fn write_executable_script(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mut child = std::process::Command::new("tee")
        .arg("--")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动写入可执行脚本子进程失败：{e}"))?;
    let write_err = {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "写入可执行脚本子进程缺少 stdin 管道".to_owned())?;
        stdin.write_all(contents).err()
    };
    let output = child
        .wait_with_output()
        .map_err(|e| format!("等待写入可执行脚本子进程失败：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "写入可执行脚本 {} 失败（{}）：{}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if let Some(err) = write_err {
        return Err(format!("向写入子进程传输 {} 失败：{err}", path.display()));
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("设置可执行脚本 {} 权限失败：{e}", path.display()))?;
    Ok(())
}

/// 经短生命周期 `install` 子进程复制可执行文件并设 `0755` 权限，避免父测试进程持有目标可写 fd 时，
/// 与同进程其他并发 `spawn` 撞出 Linux `ETXTBSY`。
pub(crate) fn copy_executable(src: &Path, dst: &Path) -> Result<(), String> {
    let output = std::process::Command::new("install")
        .args(["-m", "0755", "--"])
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("启动复制可执行文件子进程失败：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "复制可执行文件 {} 到 {} 失败（{}）：{}",
            src.display(),
            dst.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}
