// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::{execute::start_turn, test_support::*, types::*};
use crate::session::ApiError;
use lattice_agent::testing::FakeStreamingLlmClient;
use lattice_session::store::*;
use std::sync::Arc;

fn id() -> lattice_conversation::TurnId {
    lattice_conversation::TurnId::parse(&uuid::Uuid::new_v4().to_string()).unwrap()
}
fn seed(
    fixture: &TestFixture,
) -> (
    lattice_conversation::SessionId,
    lattice_conversation::TurnId,
) {
    let sid =
        lattice_conversation::SessionId::parse(&uuid::Uuid::new_v4().simple().to_string()).unwrap();
    let turn = id();
    let lock = fixture.store.try_lock_session(sid).unwrap();
    let config = FrozenTurnConfig {
        effort: None,
        agent_name: lattice_session::AgentName::parse("test").unwrap(),
        model: lattice_conversation::ModelId::parse("old-model").unwrap(),
        provider: lattice_conversation::ProviderId::parse("openai-compatible").unwrap(),
        system_prompt: None,
        catalog: ToolCatalogSnapshot::new(vec![]).unwrap(),
        limits: TurnExecutionLimits {
            timeout_secs: lattice_session::TurnTimeout::default(),
            max_model_steps: 32,
            max_model_attempts: 1,
        },
    };
    let settings = SessionSettings::for_test(&config);
    let settings_version = settings.version().unwrap();
    fixture
        .store
        .create_session(
            &lock,
            fixture.root.project_path(),
            settings,
            chrono::Utc::now(),
        )
        .unwrap();
    let channel = lattice_context::Channel::parse("cli").expect("测试通道名 cli 应合法");
    fixture
        .store
        .accept_turn(
            &lock,
            AcceptTurn {
                session_id: sid,
                turn_id: turn,
                project_path: fixture.root.project_path(),
                trigger_channel: channel.clone(),
                inputs: vec![(
                    channel,
                    TurnInput::text("old request".into()).expect("构造测试输入"),
                )],
                accepted_at: chrono::Utc::now(),
                timezone: lattice_session::InputTimeZone::utc_fallback(),
                config,
                settings_version,
                expected_position: None,
            },
        )
        .unwrap();
    (sid, turn)
}

#[tokio::test]
async fn projection_failures_use_a_generic_non_retryable_diagnostic() {
    use lattice_llm::protocol::projection::ProjectionError;

    struct FailingProjection(ProjectionError);
    #[async_trait::async_trait]
    impl lattice_agent::LlmClient for FailingProjection {
        async fn stream_chat(
            &self,
            _request: lattice_llm::ChatRequest,
            _images: Arc<dyn lattice_llm::ImageSource>,
            _control: lattice_llm::StreamControl,
        ) -> std::result::Result<lattice_llm::LlmStream, Box<dyn std::error::Error + Send + Sync>>
        {
            Err(Box::new(lattice_llm::LlmError::Projection(self.0.clone())))
        }
    }
    let error = ProjectionError::InvalidStep {
        detail: "private-call-detail",
    };
    let fixture = setup_fixture(Arc::new(FailingProjection(error)), &[]);
    let (detail, _) = fixture.run(fixture.request.clone()).await;
    assert_eq!(detail.summary.outcome, PublicTurnOutcome::Failed);
    let step = &detail.steps[0];
    assert_eq!(step.attempts.len(), 1);
    assert!(step.slots.is_empty());
    let AttemptEndDetail::Stopped {
        cause,
        diagnostic,
        partial_text,
    } = &step.attempts[0].end
    else {
        panic!("projection failure must stop the attempt");
    };
    assert_eq!(*cause, StopCause::ProviderError { retryable: false });
    assert_eq!(*partial_text, None);
    assert_eq!(
        diagnostic.as_deref(),
        Some("provider request projection failed")
    );
}

#[tokio::test]
async fn injected_turn_strictly_enforces_session_settings_effort() {
    use lattice_conversation::Effort::{High, Low};
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .build(),
    );
    let mut fixture = setup_fixture(llm.clone(), &[]);
    fixture.update_settings(|s| {
        s.profile.default_effort = Some(Low);
        s.effort = Some(High);
    });
    fixture.request.test_llm.as_mut().unwrap().2 = vec![Low, High];
    let (preserved, _) = fixture.run(fixture.request.clone()).await;
    assert_eq!(
        fixture
            .store
            .begin_read()
            .unwrap()
            .turn_config(preserved.session_id, preserved.turn_id)
            .unwrap()
            .effort,
        Some(High)
    );
    let mut rejected_req = fixture.request.clone();
    rejected_req.test_llm.as_mut().unwrap().2 = vec![Low];
    let (execution, _) = fixture.start(rejected_req);
    let Err(ApiError::Configuration(rej)) = execution.acceptance.await.unwrap() else {
        panic!("expected strict effort rejection from session settings");
    };
    assert!(
        rej.to_string().contains("(from session settings)"),
        "实际诊断：{rej}"
    );
    assert_eq!(llm.call_count(), 1);
}

#[tokio::test]
async fn wrong_workspace_is_rejected_before_acceptance_or_provider() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let (sid, old) = seed(&fixture);
    let before = fixture
        .store
        .begin_read()
        .unwrap()
        .turn_detail(sid, old)
        .unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let sentinel = elsewhere.path().join("sentinel");
    std::fs::write(&sentinel, "untouched").unwrap();
    let mut request = fixture.request.clone();
    request.session_id = sid;
    let execution = start_turn(
        fixture.api.clone(),
        id(),
        crate::LocalWorkspaceRoot::from_path(elsewhere.path()).unwrap(),
        request,
    );
    assert!(matches!(
        execution.acceptance.await.unwrap(),
        Err(ApiError::Conflict(_))
    ));
    assert!(execution.completion.await.unwrap().is_err());
    assert_eq!(llm.call_count(), 0);
    assert_eq!(
        fixture
            .store
            .begin_read()
            .unwrap()
            .turn_detail(sid, old)
            .unwrap(),
        before
    );
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "untouched");
}

#[tokio::test]
async fn session_turns_do_not_create_or_require_workspace_history() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let projects_dir = fixture.layout.projects_dir();
    let (first, _) = fixture.run(fixture.request.clone()).await;
    assert!(!projects_dir.exists(), "新建会话不应创建 projects/ 目录");
    let mut request = fixture.request.clone();
    request.session_id = first.session_id;
    let (second, _) = fixture.run(request).await;
    assert_eq!(second.summary.outcome, PublicTurnOutcome::Completed);
    assert!(
        !projects_dir.exists(),
        "续写会话不应创建或依赖 projects/ 目录"
    );
    assert_eq!(llm.call_count(), 2);
}

#[tokio::test]
async fn orphaned_turn_allows_send_without_mutating_old_facts_or_events() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let (sid, old) = seed(&fixture);
    let before = fixture
        .api
        .read(move |read| read.turn_detail(sid, old))
        .await
        .unwrap();
    assert_eq!(before.summary.progress, StepProgress::Reserved);
    let mut request = fixture.request.clone();
    request.session_id = sid;
    let (new, events) = fixture.run(request).await;
    assert_ne!(new.turn_id, old);
    let read = fixture.store.begin_read().unwrap();
    assert_eq!(read.turn_detail(sid, old).unwrap(), before);
    assert_eq!(llm.call_count(), 1);
    assert_eq!(read.log(sid).unwrap().nodes.len(), 5);
    let terminal: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            TurnEvent::TurnCompleted { turn, .. }
            | TurnEvent::TurnFailed { turn, .. }
            | TurnEvent::TurnCancelled { turn, .. } => Some(turn.turn_id),
            _ => None,
        })
        .collect();
    assert_eq!(terminal, vec![new.turn_id]);
}

#[tokio::test]
async fn used_turn_conflicts_before_configuration_and_never_runs_twice() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let (first, _) = fixture.run(fixture.request.clone()).await;
    let mut retry = fixture.request.clone();
    retry.test_llm = None;
    let execution = start_turn(
        fixture.api.clone(),
        first.turn_id,
        fixture.root.clone(),
        retry.clone(),
    );
    assert!(matches!(
        execution.acceptance.await.unwrap(),
        Err(ApiError::Conflict(
            crate::session::RequestConflict::TurnIdUsed
        ))
    ));
    assert!(execution.completion.await.unwrap().is_err());
    let ch = Channel::parse("cli").expect("测试通道名应合法");
    retry.payload = TurnPayload::Submit {
        trigger_channel: ch.clone(),
        inputs: vec![(ch, TurnInput::text("hello ".into()).expect("构造测试输入"))],
        timezone: None,
    };
    let conflict = start_turn(
        fixture.api.clone(),
        first.turn_id,
        fixture.root.clone(),
        retry,
    );
    assert!(matches!(
        conflict.acceptance.await.unwrap(),
        Err(ApiError::Conflict(
            crate::session::RequestConflict::TurnIdUsed
        ))
    ));
    assert!(conflict.completion.await.unwrap().is_err());
    assert_eq!(llm.call_count(), 1);
    let mut independent = fixture.request.clone();
    independent.session_id = first.session_id;
    let (second, _) = fixture.run(independent).await;
    assert_ne!(second.turn_id, first.turn_id);
    assert_eq!(llm.call_count(), 2);
}

#[tokio::test]
async fn absent_session_fails_before_startup_and_injected_store_remains_authoritative() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let mut invalid = fixture.request.clone();
    invalid.session_id =
        lattice_conversation::SessionId::parse("00000000000000000000000000000001").unwrap();
    let (execution, _) = fixture.start(invalid);
    assert!(
        matches!(execution.acceptance.await.unwrap(), Err(ApiError::Store(error)) if matches!(error.as_ref(), StoreError::NotFound { .. }))
    );
    assert!(execution.completion.await.unwrap().is_err());
    assert_eq!(llm.call_count(), 0);
    let execution = start_turn(
        fixture.api.clone(),
        id(),
        fixture.root.clone(),
        fixture.request.clone(),
    );
    let TurnAcceptance::Accepted { turn } = execution.acceptance.await.unwrap().unwrap() else {
        panic!("accepted")
    };
    execution.completion.await.unwrap().unwrap();
    assert_eq!(
        fixture
            .store
            .begin_read()
            .unwrap()
            .log(turn.session_id)
            .unwrap()
            .nodes
            .len(),
        3
    );
    assert_eq!(llm.call_count(), 1);
}

#[tokio::test]
async fn cancelled_before_first_request_closes_reserved_step_without_attempt() {
    let llm = Arc::new(FakeStreamingLlmClient::builder().build());
    let fixture = setup_fixture(llm.clone(), &[]);
    let mut request = fixture.request.clone();
    request.cancel_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
    let (detail, events) = fixture.run(request).await;
    assert_eq!(llm.call_count(), 0);
    assert_eq!(detail.steps.len(), 1);
    assert!(detail.steps[0].attempts.is_empty());
    assert_eq!(
        detail.steps[0].end,
        StepEnd::Stop {
            cause: StopCause::Cancelled
        }
    );
    assert!(detail.summary.progress.is_closed());
    assert!(
        matches!(events.last(), Some(TurnEvent::TurnCancelled { step, .. }) if step == &detail.steps[0])
    );
}

#[tokio::test]
async fn continue_at_library_step_limit_closes_reserved_step_32_without_request() {
    use lattice_conversation::*;
    use lattice_llm::testing::ScriptEvent;
    let mut builder = FakeStreamingLlmClient::builder();
    for _ in 0..MAX_MODEL_STEPS {
        let message = NativeMessage::new(
            MessageRole::Assistant,
            Some(lattice_conversation::ReplayOrigin {
                protocol: Protocol::ChatCompletions,
                provider_id: lattice_conversation::ProviderId::parse("local").unwrap(),
            }),
            vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: UnboundToolCall {
                    provider_call_id: Some("read".into()),
                    name: "observe__workspace".into(),
                    arguments: serde_json::json!({
                        "request": {"mode": "read_file", "path": "src/lib.rs"}
                    }),
                },
            })],
        );
        builder = builder.push_events(
            lattice_llm::testing::parts_events(message.parts)
                .into_iter()
                .chain([ScriptEvent::Done {
                    finish_reason: lattice_conversation::FinishReason::tool_calls(),
                    usage: None,
                }])
                .collect(),
        );
    }
    let llm = Arc::new(builder.build());
    let fixture = setup_fixture(llm.clone(), &["observe__workspace"]);
    let (detail, events) = fixture.run(fixture.request.clone()).await;
    assert_eq!(llm.call_count(), MAX_MODEL_STEPS as usize);
    assert_eq!(detail.steps.len(), MAX_MODEL_STEPS as usize + 1);
    for step in &detail.steps[..MAX_MODEL_STEPS as usize] {
        assert_eq!(step.end, StepEnd::Continue);
        assert!(step.progress.is_closed());
    }
    let limit = detail.steps.last().unwrap();
    assert_eq!(limit.key.ordinal, MAX_MODEL_STEPS);
    assert!(limit.attempts.is_empty());
    assert!(limit.slots.is_empty());
    assert_eq!(
        limit.end,
        StepEnd::Stop {
            cause: StopCause::ModelStepLimit
        }
    );
    assert_eq!(detail.summary.progress, limit.progress);
    assert!(events.iter().all(|event| !matches!(event,
        TurnEvent::ModelStarted { key, .. } if key.model_step_ordinal >= MAX_MODEL_STEPS)));
    assert!(events.iter().any(|event| matches!(event,
        TurnEvent::StepClosed { step } if step.key.ordinal == MAX_MODEL_STEPS - 1)));
    assert!(
        matches!(events.last(), Some(TurnEvent::TurnFailed { step, summary, .. }) if step == limit && summary == &detail.summary)
    );
}

#[tokio::test]
async fn raced_existing_turn_conflicts_across_distinct_sessions() {
    let llm = Arc::new(
        FakeStreamingLlmClient::builder()
            .push_events(happy_events())
            .build(),
    );
    let fixture = setup_fixture(llm.clone(), &[]);
    let loser_session = fixture.create_session();
    let mut loser_request = fixture.request.clone();
    loser_request.session_id = loser_session;
    let turn_id = id();
    let observer = Arc::new(super::observer::ObserverSink::default());
    let (entered, entry) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *observer.before_accept.lock().unwrap() = Some((entered, resume));
    let execution = super::execute::start_execution(super::execute::ExecutionInput {
        session: fixture.api.clone(),
        turn_id,
        workspace: fixture.root.clone(),
        request: loser_request,
        prepared_model: None,
        prepared_settings: None,
        io: None,
        shutdown: Arc::default(),
        observer,
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entry)
        .await
        .unwrap()
        .unwrap();
    // 另一个 Session 的提交在前置查重之后获胜；输家事务内命中 TurnId 查重并返回冲突。
    let winner = start_turn(
        fixture.api.clone(),
        turn_id,
        fixture.root.clone(),
        fixture.request.clone(),
    );
    assert!(matches!(
        winner.acceptance.await.unwrap().unwrap(),
        TurnAcceptance::Accepted { .. }
    ));
    winner.completion.await.unwrap().unwrap();
    release.send(()).unwrap();
    assert!(matches!(
        execution.acceptance.await.unwrap(),
        Err(ApiError::Conflict(
            crate::session::RequestConflict::TurnIdUsed
        ))
    ));
    assert!(matches!(
        execution.completion.await.unwrap(),
        Err(ApiError::Conflict(
            crate::session::RequestConflict::TurnIdUsed
        ))
    ));
    assert_eq!(llm.call_count(), 1);
}
