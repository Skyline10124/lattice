// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 逐次测量同一槽位的 256 次子调用。计时只覆盖写事务，读回计量放在计时之外。

use std::{fs, time::Instant};

use chrono::Utc;
use lattice_conversation::{
    FinishReason, InvocationId, MessagePart, MessageRole, MessageSemantic, ModelAttemptKey,
    ModelId, NativeMessage, ProviderId, SessionId, SubcallChange, SubcallDispatch, SubcallEffect,
    SubcallEffects, SubcallOutcome, TurnId, UnboundToolCall, UsageCompleteness, canonical_json,
};
use lattice_session::{StateLayout, store::*};
use serde_json::json;

fn start(db: &SessionStore) -> (SessionExecutionLock, InvocationId, NodeRef) {
    let session_id = SessionId::parse("11111111111141118111111111111111").unwrap();
    let turn_id = TurnId::parse("00000000-0000-4000-8000-000000000001").unwrap();
    let id = InvocationId::parse("00000000-0000-4000-8000-000000000002").unwrap();
    let lock = db.try_lock_session(session_id).unwrap();
    let project = ProjectPath::from_bytes("/measurement").unwrap();
    let agent_name = AgentName::parse("measure").unwrap();
    let provider = ProviderId::parse("openai").unwrap();
    let model = ModelId::parse("model").unwrap();
    let settings = SessionSettings {
        node_names: vec!["local".into()],
        profile: EffectiveProfile {
            agent_name: agent_name.clone(),
            description: None,
            default_model: None,
            default_effort: None,
            timeout_secs: TurnTimeout::default(),
            retry: RetryPolicy::default(),
        },
        system_prompt: None,
        model: Some(lattice_conversation::ModelRef::new(
            provider.clone(),
            model.clone(),
        )),
        effort: None,
    };
    let settings_version = settings.version().unwrap();
    let now = Utc::now();
    db.create_session(&lock, project.clone(), settings, now)
        .unwrap();
    let channel = Channel::parse("cli").unwrap();
    let config = FrozenTurnConfig {
        agent_name,
        provider: provider.clone(),
        model,
        effort: None,
        system_prompt: None,
        catalog: ToolCatalogSnapshot::new(vec![ToolCatalogEntry {
            name: "act".into(),
            tool_identity: "measure".into(),
            description: "测量".into(),
            input_schema: json!({"type":"object"}),
        }])
        .unwrap(),
        limits: TurnExecutionLimits {
            timeout_secs: TurnTimeout::default(),
            max_model_steps: 32,
            max_model_attempts: 3,
        },
    };
    let accepted = db
        .accept_turn(
            &lock,
            AcceptTurn {
                session_id,
                turn_id,
                project_path: project,
                trigger_channel: channel.clone(),
                inputs: vec![(channel, TurnInput::text("测量".into()).unwrap())],
                settings_version,
                config,
                accepted_at: now,
                timezone: InputTimeZone::utc_fallback(),
                expected_position: None,
            },
        )
        .unwrap();
    let AcceptedTurn::Accepted(turn) = accepted else {
        unreachable!()
    };
    let key = ModelAttemptKey {
        turn_id,
        model_step_ordinal: 0,
        attempt_ordinal: 0,
    };
    let origin = AttemptOrigin {
        protocol: AttemptProtocol::ChatCompletions,
        provider_id: provider,
    };
    db.start_request(&lock, key, origin.clone(), now).unwrap();
    let reply = CompleteReply {
        finish_reason: FinishReason::tool_calls(),
        key,
        usage: None,
        usage_kind: UsageCompleteness::Partial,
        cost: None,
        message: NativeMessage::new(
            MessageRole::Assistant,
            Some(origin.clone()),
            vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: UnboundToolCall {
                    provider_call_id: Some("call-1".into()),
                    name: "act".into(),
                    arguments: json!({}),
                },
            })],
        ),
        origin,
    };
    let calls = db.register_calls(&lock, reply, &[id], now).unwrap();
    db.start_invocation(&lock, &calls.bindings[0], now).unwrap();
    (
        lock,
        id,
        NodeRef {
            session_id,
            node: turn.steps[0].node,
        },
    )
}

fn write_bytes() -> u64 {
    fs::read_to_string("/proc/self/io")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("write_bytes: "))
        .unwrap()
        .parse()
        .unwrap()
}

#[derive(Default)]
struct Samples {
    micros: Vec<u64>,
    encoded: Vec<u64>,
    written: Vec<u64>,
}

impl Samples {
    fn measure<T>(
        &mut self,
        db: &SessionStore,
        node: NodeRef,
        write: impl FnOnce() -> Result<T>,
    ) -> T {
        let before = write_bytes();
        let start = Instant::now();
        let value = write().unwrap();
        self.micros.push(start.elapsed().as_micros() as u64);
        self.written.push(write_bytes() - before);
        let step = db.begin_read().unwrap().node(node).unwrap();
        // 记录含 4 字节格式版本头和规范 JSON 正文。
        self.encoded
            .push(4 + canonical_json(&serde_json::to_value(step).unwrap()).len() as u64);
        value
    }

    fn report(self) {
        for (name, mut values) in [
            ("耗时（微秒）", self.micros),
            ("步骤编码（字节）", self.encoded),
            ("进程写入（字节）", self.written),
        ] {
            values.sort_unstable();
            let percentile = |p: usize| values[(values.len() * p).div_ceil(100) - 1];
            println!(
                "{name} p50={} p95={} 最大={} 累计={}",
                percentile(50),
                percentile(95),
                values.last().unwrap(),
                values.iter().sum::<u64>()
            );
        }
    }
}

#[test]
#[ignore = "手动测量整步重写的耗时和字节数"]
fn measure_subcall_commits() {
    for (label, preview, target) in [("典型档", 600, 50), ("上限档", 1024, 16250)] {
        let dir = tempfile::tempdir().unwrap();
        let db = SessionStore::create(&StateLayout::in_state_root(dir.path())).unwrap();
        let (lock, id, node) = start(&db);
        let args = json!({"text":"x".repeat(preview)});
        let mut samples = Samples::default();
        for _ in 0..256 {
            let input = SubcallDispatch::new("local".into(), "fs".into(), "write".into(), &args);
            let ordinal = samples.measure(&db, node, || {
                db.dispatch_subcall(&lock, id, input, Utc::now())
            });
            let outcome = SubcallOutcome::Succeeded {
                content_bytes: Some(10),
            };
            let effects = SubcallEffects::Complete {
                entries: vec![SubcallEffect {
                    handle: "fs".into(),
                    kind: "file".into(),
                    changes: vec![SubcallChange {
                        target: "a".repeat(target),
                        action: "write".into(),
                        residue: "present".into(),
                    }],
                }],
            };
            samples.measure(&db, node, || {
                db.settle_subcall(&lock, id, ordinal, outcome, effects, Utc::now())
            });
        }
        println!("{label}，512 次提交");
        samples.report();
    }
}
