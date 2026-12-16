// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::super::migrations::{MIN_UPGRADE_VERSION, REGISTRY, VersionStep};
use super::*;
use lattice_conversation::{Effort, ModelRef};
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

pub(super) fn populate_fixture_store(db: &SessionStore) {
    let ts = |seconds| now() + chrono::Duration::seconds(seconds);
    let lock = db.try_lock_session(sid(1)).unwrap();
    let mut settings = SessionSettings {
        node_names: vec!["local".into()],
        profile: EffectiveProfile {
            agent_name: agent("alpha"),
            description: Some("会话一专用代理".into()),
            default_model: Some(ModelRef::new(provider("openai"), model("model-default"))),
            default_effort: Some(Effort::Medium),
            timeout_secs: TurnTimeout::new(180).unwrap(),
            retry: RetryPolicy::new(4, 250, 2_000).unwrap(),
        },
        system_prompt: Some("保留旧会话的系统提示".into()),
        model: Some(ModelRef::new(provider("openai"), model("model-override"))),
        effort: Some(Effort::High),
    };
    db.create_session(&lock, project(1), settings.clone(), ts(0))
        .unwrap();
    let mut cfg = config();
    cfg.model = model("model-override");
    cfg.effort = Some(Effort::High);
    cfg.system_prompt = Some("保留旧会话的系统提示".into());
    cfg.limits.timeout_secs = TurnTimeout::new(180).unwrap();
    cfg.limits.max_model_attempts = 5;
    let mut input = accept(sid(1), tid(1));
    input.config = cfg.clone();
    input.settings_version = settings.version().unwrap();
    input.accepted_at = ts(10);
    input.timezone = InputTimeZone::new(
        IanaTimeZone::parse("Asia/Shanghai").unwrap(),
        TimeZoneSource::User,
    )
    .unwrap();
    input.inputs = vec![(
        channel("ipc"),
        TurnInput::new(vec![
            TurnInputPart::Text {
                text: "带图的旧会话".into(),
            },
            TurnInputPart::Image {
                bytes: b"\x89PNG\r\n\x1a\nimage-png".to_vec(),
            },
            TurnInputPart::Image {
                bytes: b"\xff\xd8\xff\xe0image-jpeg".to_vec(),
            },
        ])
        .unwrap(),
    )];
    db.accept_turn(&lock, input).unwrap();
    db.start_request(&lock, key(tid(1), 0, 0), origin(), ts(20))
        .unwrap();
    let calls = db
        .register_calls(&lock, reply(key(tid(1), 0, 0), 1), &[iid(1)], ts(30))
        .unwrap();
    db.start_invocation(&lock, &calls.bindings[0], ts(31))
        .unwrap();
    let ordinal = db
        .dispatch_subcall(&lock, iid(1), dispatch(), ts(32))
        .unwrap();
    db.settle_subcall(
        &lock,
        iid(1),
        ordinal,
        lattice_conversation::SubcallOutcome::Succeeded {
            content_bytes: Some(12),
        },
        lattice_conversation::SubcallEffects::Complete { entries: vec![] },
        ts(33),
    )
    .unwrap();
    db.finish_invocation(
        &lock,
        TerminalInput {
            invocation_id: iid(1),
            terminal: terminal(&calls.bindings[0], ok_reply()),
        },
        ts(40),
    )
    .unwrap();
    db.close_step(
        &lock,
        CloseStep::Continue {
            key: step(tid(1), 0),
        },
        ts(60),
    )
    .unwrap();
    db.start_request(&lock, key(tid(1), 1, 0), origin(), ts(70))
        .unwrap();
    db.close_step(
        &lock,
        CloseStep::Finish(Box::new(reply(key(tid(1), 1, 0), 0))),
        ts(80),
    )
    .unwrap();
    db.apply_context_op(
        &lock,
        ApplyContextOp::new(
            sid(1),
            project(1),
            ContextOp::new(
                channel("cli"),
                vec![ContextEdit::strip_reasoning(NodeId(2))],
            )
            .unwrap(),
            ts(90),
        ),
    )
    .unwrap();
    db.rewind(&lock, NodeId(1), &project(1), ts(100)).unwrap();
    db.feed_input(
        &lock,
        FeedInput {
            session_id: sid(1),
            project_path: project(1),
            channel: channel("cli"),
            input: TurnInput::text("另一条分支".into()).unwrap(),
            accepted_at: ts(110),
            timezone: InputTimeZone::new(
                IanaTimeZone::parse("America/New_York").unwrap(),
                TimeZoneSource::Client,
            )
            .unwrap(),
            expected_position: None,
        },
    )
    .unwrap();
    db.trigger_turn(
        &lock,
        TriggerTurn {
            session_id: sid(1),
            turn_id: tid(2),
            project_path: project(1),
            trigger_channel: channel("cli"),
            config: cfg.clone(),
            accepted_at: ts(120),
            settings_version: settings.version().unwrap(),
            expected_position: None,
        },
    )
    .unwrap();
    db.start_request(&lock, key(tid(2), 0, 0), origin(), ts(130))
        .unwrap();
    db.close_step(
        &lock,
        CloseStep::Finish(Box::new(reply(key(tid(2), 0, 0), 0))),
        ts(140),
    )
    .unwrap();
    for (turn_id, texts) in [
        (tid(3), vec![Some("断流前已收到的部分正文"), None]),
        (tid(4), vec![Some("用户取消前输出的正文")]),
    ] {
        let mut input = accept(sid(1), turn_id);
        input.config = cfg.clone();
        input.settings_version = settings.version().unwrap();
        db.accept_turn(&lock, input).unwrap();
        for (index, text) in texts.iter().enumerate() {
            let key = key(turn_id, 0, index as u32);
            db.start_request(&lock, key, origin(), ts(141 + index as i64))
                .unwrap();
            let cause = if turn_id == tid(3) {
                StopCause::ProviderError { retryable: true }
            } else {
                StopCause::Cancelled
            };
            let mut stop = stopped(key, cause);
            stop.partial_text = text.map(str::to_owned);
            db.stop_attempt(&lock, stop, ts(144 + index as i64))
                .unwrap();
        }
        if turn_id == tid(3) {
            let key = key(turn_id, 0, texts.len() as u32);
            db.start_request(&lock, key, origin(), ts(147)).unwrap();
            db.close_step(&lock, CloseStep::Finish(Box::new(reply(key, 0))), ts(148))
                .unwrap();
        }
    }
    for (n, at, outcome, stop) in [
        (5, ts(150), ToolOutcome::Cancelled, DispatchStop::Cancelled),
        (6, ts(160), ToolOutcome::Deadline, DispatchStop::Deadline),
    ] {
        let turn = tid(n);
        let mut input = accept(sid(1), turn);
        input.config = cfg.clone();
        input.settings_version = settings.version().unwrap();
        input.accepted_at = at;
        db.accept_turn(&lock, input).unwrap();
        let request = key(turn, 0, 0);
        db.start_request(&lock, request, origin(), at).unwrap();
        let calls = db
            .register_calls(&lock, reply(request, 1), &[iid(n)], at)
            .unwrap();
        db.start_invocation(&lock, &calls.bindings[0], at).unwrap();
        db.finish_invocation(
            &lock,
            TerminalInput {
                invocation_id: iid(n),
                terminal: terminal(&calls.bindings[0], outcome),
            },
            at,
        )
        .unwrap();
        db.close_step(
            &lock,
            CloseStep::StopExecuting {
                key: calls.key,
                stop,
            },
            at,
        )
        .unwrap();
    }
    db.rewind(&lock, NodeId(4), &project(1), ts(170)).unwrap();
    settings.effort = Some(Effort::Low);
    settings.system_prompt = Some("更新后的会话设置提示".into());
    db.update_settings(&lock, &project(1), settings, ts(180))
        .unwrap();

    let second = db.try_lock_session(sid(2)).unwrap();
    db.create_session(
        &second,
        project(2),
        SessionSettings {
            node_names: vec![],
            profile: EffectiveProfile {
                agent_name: agent("beta"),
                description: Some("第二会话草稿代理".into()),
                default_model: Some(ModelRef::new(provider("openai"), model("model-beta"))),
                default_effort: Some(Effort::Low),
                timeout_secs: TurnTimeout::new(90).unwrap(),
                retry: RetryPolicy::new(1, 100, 1_000).unwrap(),
            },
            system_prompt: Some("第二会话系统提示".into()),
            model: Some(ModelRef::new(provider("openai"), model("model-beta"))),
            effort: Some(Effort::Low),
        },
        ts(190),
    )
    .unwrap();
}

#[derive(Serialize)]
pub(super) struct StoreProjection {
    sessions: Vec<SessionProjection>,
    pub(super) blobs: Vec<BlobProjection>,
}

#[derive(Serialize)]
struct SessionProjection {
    session: SessionRecord,
    settings: SessionSettings,
    nodes: Vec<NodeProjection>,
    turns: Vec<TurnProjection>,
}

#[derive(Serialize)]
struct NodeProjection {
    id: NodeId,
    node: Value,
}

#[derive(Serialize)]
struct TurnProjection {
    turn_id: TurnId,
    start_node: NodeRef,
    config: FrozenTurnConfig,
}

#[derive(Serialize)]
pub(super) struct BlobProjection {
    sha256: String,
    pub(super) bytes_hex: String,
}

// 夹具比较完整逻辑记录，包含从独立表读回的子调用。
pub(super) fn project_node(node: &Node) -> Value {
    let mut value = json!(node);
    if let Node::Step { slots, .. } = node {
        for (index, slot) in slots.iter().enumerate() {
            value["slots"][index]["subcalls"] = json!(slot.subcalls);
        }
    }
    value
}

pub(super) fn project_store(db: &SessionStore) -> StoreProjection {
    let read = db.begin_read().unwrap();
    let mut ids = Vec::new();
    let mut after = None;
    loop {
        let page = read.list(after, 100).unwrap();
        ids.extend(page.items.into_iter().map(|row| row.session_id));
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    ids.sort_by_key(|id| id.to_string());
    let mut sessions = Vec::new();
    let mut digests = BTreeSet::new();
    for session_id in ids {
        let mut log = read.log(session_id).unwrap();
        log.nodes.sort_by_key(|row| row.node.id);
        let mut nodes = Vec::new();
        let mut turns = Vec::new();
        for row in log.nodes {
            let id = row.node.id;
            let node = read
                .node(NodeRef {
                    session_id,
                    node: id,
                })
                .unwrap();
            let mut collect_images =
                |message: &NativeMessage<lattice_conversation::BoundToolCall>| {
                    for part in &message.parts {
                        if let MessageSemantic::Image { image } = &part.semantic {
                            digests.insert(image.sha256);
                        }
                    }
                };
            match &node {
                Node::Input { input, .. } => collect_images(input.message()),
                Node::ContextOp { op, .. } => {
                    for edit in op.edits() {
                        if let ContextEdit::ReplaceInput { message, .. } = edit {
                            collect_images(message.as_message());
                        }
                    }
                }
                Node::Root | Node::Step { .. } => {}
            }
            nodes.push(NodeProjection {
                id,
                node: project_node(&node),
            });
            if let Some(start) = row.turn_start {
                let turn_id = start.turn_id;
                turns.push(TurnProjection {
                    turn_id,
                    start_node: read
                        .turn_node(turn_id)
                        .unwrap()
                        .expect("轮次必须有起始节点"),
                    config: read.turn_config(session_id, turn_id).unwrap(),
                });
            }
        }
        turns.sort_by_key(|turn| turn.start_node.node);
        sessions.push(SessionProjection {
            session: read.session(session_id).unwrap(),
            settings: read.session_settings(session_id).unwrap(),
            nodes,
            turns,
        });
    }
    let blobs = digests
        .into_iter()
        .map(|digest| BlobProjection {
            sha256: hex_digest::encode_hex(&digest),
            bytes_hex: encode_bytes_hex(&read.with_blob(&digest, |raw| raw.to_vec()).unwrap()),
        })
        .collect();
    StoreProjection { sessions, blobs }
}

pub(super) fn encode_bytes_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(super) fn assert_projection_eq(actual: &Value, expected: &Value, label: &str) {
    let compare = |actual: &Value, expected: &Value, field: &str| {
        assert!(
            actual == expected,
            "{label} {field}不符\n实际：\n{}\n预期：\n{}",
            serde_json::to_string_pretty(actual).unwrap(),
            serde_json::to_string_pretty(expected).unwrap(),
        );
    };
    let actual_sessions = actual["sessions"]
        .as_array()
        .expect("实际会话列表必须为数组");
    let expected_sessions = expected["sessions"]
        .as_array()
        .expect("预期会话列表必须为数组");
    let identities = |sessions: &[Value]| -> Value {
        sessions
            .iter()
            .map(|session| session["session"]["session_id"].clone())
            .collect()
    };
    compare(
        &identities(actual_sessions),
        &identities(expected_sessions),
        "投影不符 — 会话列表/身份",
    );
    for (actual, expected) in actual_sessions.iter().zip(expected_sessions) {
        let id = expected["session"]["session_id"]
            .as_str()
            .expect("预期会话身份必须为字符串");
        for (field, description) in [
            ("session", "session（含当前节点）"),
            ("settings", "settings"),
            ("nodes", "nodes"),
            ("turns", "turns"),
        ] {
            compare(
                &actual[field],
                &expected[field],
                &format!("会话 {id} 的 {description}"),
            );
        }
        compare(actual, expected, &format!("会话 {id} 的投影字段集合"));
    }
    compare(&actual["blobs"], &expected["blobs"], "blobs ");
    compare(actual, expected, "投影字段集合");
}

const GENERATE_COMMAND: &str = "cargo test -p lattice-session --lib store::tests::upgrade_gate::generate_current_version_fixture -- --ignored --exact --nocapture";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store-format")
}

fn verify_registry(min: u32, version: u32, registry: &[VersionStep]) {
    assert!(
        version >= min,
        "格式版本常量 VERSION = v{version} 小于保留起点 v{min}"
    );
    let expected_steps: Vec<_> = (min..version).map(|from| (from, from + 1)).collect();
    for (index, &(from, to)) in expected_steps.iter().enumerate() {
        let Some(actual) = registry.get(index) else {
            panic!(
                "转换登记表 REGISTRY 缺少步骤 v{from} -> v{to}（当前 VERSION = v{version}，请在 store/migrations.rs 的 REGISTRY 补齐转换或硬切登记）"
            );
        };
        assert!(
            (actual.from, actual.to) == (from, to),
            "转换登记表 REGISTRY 第 {} 项不匹配：期望 v{from} -> v{to}，实际为 v{} -> v{}",
            index + 1,
            actual.from,
            actual.to,
        );
    }
    if let Some(extra) = registry.get(expected_steps.len()) {
        panic!(
            "转换登记表 REGISTRY 存在超出 v{min}..=v{version} 的多余步骤：v{} -> v{}",
            extra.from, extra.to,
        );
    }
}

fn collect_fixtures(dir: &Path, min: u32, version: u32) -> Vec<(u32, PathBuf, PathBuf)> {
    let mut fixtures = Vec::new();
    for v in min..=version {
        let db = dir.join(format!("v{v}.redb"));
        let expected = dir.join(format!("v{v}.expected.json"));
        assert!(
            db.is_file(),
            "缺少格式版本 v{v} 的夹具库：{}（如为当前版本，可运行 {GENERATE_COMMAND} 生成；历史版本请补回对应夹具）",
            db.display(),
        );
        assert!(
            expected.is_file(),
            "缺少格式版本 v{v} 的预期结果文件：{}（如为当前版本，可运行 {GENERATE_COMMAND} 生成；历史版本请补回并按转换语义核对预期）",
            expected.display(),
        );
        fixtures.push((v, db, expected));
    }
    fixtures
}

fn verify_fixture(version: u32, db_fixture: &Path, expected_path: &Path) {
    let text = fs::read_to_string(expected_path)
        .unwrap_or_else(|err| panic!("读取预期结果文件 v{version}.expected.json 失败：{err}"));
    let expected: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("解析预期结果文件 v{version}.expected.json 失败：{err}"));
    let invalid = || {
        panic!(
            "预期结果文件 v{version}.expected.json 的顶层字段非法（仅允许 outcome=retain 配 projection，或 outcome=hard_cut 配 cut_version）"
        )
    };
    let Some(object) = expected.as_object() else {
        invalid()
    };
    let Some(outcome) = expected["outcome"].as_str() else {
        invalid()
    };
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    fs::create_dir_all(layout.lattice_root()).unwrap();
    let db_path = layout.lattice_root().join("lattice.redb");
    fs::copy(db_fixture, &db_path).unwrap();
    match outcome {
        "retain" => {
            if object.len() != 2 || !object.contains_key("projection") {
                invalid();
            }
            let actual = upgrade_store(&layout);
            if version == VERSION {
                assert!(
                    matches!(&actual, Ok(UpgradeOutcome::AlreadyCurrent { version: found }) if *found == VERSION),
                    "夹具 v{version} 期望为当前版本 v{VERSION} 并返回 AlreadyCurrent，实际结果：{actual:?}",
                );
            } else {
                assert!(
                    matches!(&actual, Ok(UpgradeOutcome::Upgraded(report)) if report.from_version == version && report.to_version == VERSION),
                    "夹具 v{version} 期望升级到 v{VERSION} 并返回 Upgraded(from=v{version}, to=v{VERSION})，实际结果：{actual:?}",
                );
            }
            let db = SessionStore::open(&layout).unwrap_or_else(|err| {
                panic!(
                    "夹具 v{version} 升级到 v{VERSION} 后 SessionStore::open 严格校验失败：{err}"
                )
            });
            assert_projection_eq(
                &serde_json::to_value(project_store(&db)).unwrap(),
                &expected["projection"],
                &format!("v{version}"),
            );
        }
        "hard_cut" => {
            if object.len() != 2 || !object.contains_key("cut_version") {
                invalid();
            }
            let Some(cut) = expected["cut_version"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
            else {
                invalid()
            };
            let before_records = upgrade::raw_records(&db_path);
            let entries = || -> BTreeSet<_> {
                fs::read_dir(layout.lattice_root())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect()
            };
            let before_entries = entries();
            let actual = upgrade_store(&layout);
            assert!(
                matches!(&actual, Err(UpgradeError::HardCut { info, .. }) if info.from_version == version && info.to_version == VERSION && info.cut_version == cut),
                "夹具 v{version} 期望在 v{cut} 触发 UpgradeError::HardCut(from=v{version}, to=v{VERSION}, cut=v{cut})，实际结果：{actual:?}",
            );
            assert_eq!(
                upgrade::raw_records(&db_path),
                before_records,
                "夹具 v{version} 硬切拒绝后原库记录或格式版本发生变化",
            );
            let actual_entries = entries();
            assert_eq!(
                actual_entries, before_entries,
                "夹具 v{version} 硬切拒绝后不得写出任何副本或临时文件，目录实际文件：{actual_entries:?}",
            );
        }
        _ => panic!(
            "预期结果文件 v{version}.expected.json 的 outcome 非法：{outcome}（仅支持 retain 或 hard_cut）"
        ),
    }
}

#[test]
fn store_format_upgrade_gate() {
    verify_registry(MIN_UPGRADE_VERSION, VERSION, REGISTRY);
    let fixtures = collect_fixtures(&fixture_dir(), MIN_UPGRADE_VERSION, VERSION);
    for (version, db_fixture, expected) in fixtures {
        verify_fixture(version, &db_fixture, &expected);
    }
}

#[test]
#[ignore = "仅在首次落盘或递增格式版本时手动运行"]
fn generate_current_version_fixture() {
    let dir = fixture_dir();
    let db_target = dir.join(format!("v{VERSION}.redb"));
    let expected_target = dir.join(format!("v{VERSION}.expected.json"));
    assert!(
        !db_target.exists() && !expected_target.exists(),
        "拒绝覆盖已有夹具：{} 或 {} 已存在",
        db_target.display(),
        expected_target.display(),
    );
    fs::create_dir_all(&dir).unwrap();
    let (_temp, layout, db) = store();
    populate_fixture_store(&db);
    let projection = project_store(&db);
    let doc = json!({
        "outcome": "retain",
        "projection": serde_json::to_value(&projection).unwrap(),
    });
    drop(db);
    let db_bytes = fs::read(layout.lattice_root().join("lattice.redb")).unwrap();
    let expected_text = serde_json::to_string_pretty(&doc).unwrap() + "\n";
    for (path, bytes) in [
        (&db_target, db_bytes.as_slice()),
        (&expected_target, expected_text.as_bytes()),
    ] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap_or_else(|err| panic!("新建夹具 {} 失败：{err}", path.display()));
        file.write_all(bytes)
            .unwrap_or_else(|err| panic!("写入夹具 {} 失败：{err}", path.display()));
        println!("已生成 {}（{} 字节）", path.display(), bytes.len());
    }
}
