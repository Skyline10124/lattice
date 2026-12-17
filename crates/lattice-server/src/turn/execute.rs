// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::{
    coordinator::{CoordinatorStoreIo, RandomIdSource, TurnCoordinator},
    observer::ObserverSink,
    tools::TurnTools,
    types::*,
};
use crate::{
    root::LocalWorkspaceRoot,
    session::{ApiError, RequestConflict, Result, SessionApi},
};
use futures::FutureExt;
use lattice_conversation::{SessionId, TurnId};
use lattice_session::store::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::oneshot;

pub(crate) struct ExecutionInput {
    pub session: SessionApi,
    pub turn_id: TurnId,
    pub workspace: LocalWorkspaceRoot,
    pub request: RunTurnRequest,
    pub prepared_model: Option<PreparedModel>,
    pub prepared_settings: Option<(SessionSettings, SettingsVersion)>,
    pub io: Option<CoordinatorStoreIo>,
    pub shutdown: Arc<AtomicBool>,
    pub observer: Arc<ObserverSink>,
}

pub(crate) struct PreparedModel {
    resolved: Arc<lattice_llm::ResolvedRequest>,
    auth: lattice_llm::auth::AuthStore,
    execution: super::saga::ModelExecution,
}

impl PreparedModel {
    /// 在接受前按会话设置完成单次准入与严格档位校验；同一 Turn 随后沿用这个网关句柄。
    pub(crate) async fn resolve(
        gateway: &Arc<lattice_llm::RequestGateway>,
        settings: &SessionSettings,
    ) -> Result<Self> {
        let auth = gateway.auth_store();
        let chosen_model = require_settings_model(settings, Some(&auth))?;
        let turn = gateway.open_turn();
        let resolved = turn
            .prepare(
                &chosen_model,
                lattice_llm::EffortPolicy::Strict(settings.effort),
            )
            .await
            .map_err(|error| prepare_rejection(&error, Some(&auth)))?;
        let execution = super::saga::ModelExecution::gateway(turn, &resolved);
        Ok(Self {
            resolved: Arc::new(resolved),
            auth,
            execution,
        })
    }
}

pub(crate) fn require_settings_model(
    settings: &SessionSettings,
    auth: Option<&lattice_llm::auth::AuthStore>,
) -> Result<lattice_conversation::ModelRef> {
    settings.model.clone().ok_or_else(|| {
        ApiError::Configuration(crate::config_rejection::ConfigRejection::new(
            "session has no model selected; choose one with /model or --model",
            auth,
        ))
    })
}

fn prepare_rejection(
    error: &lattice_llm::PrepareError,
    auth: Option<&lattice_llm::auth::AuthStore>,
) -> ApiError {
    let message = crate::configure::EffortSource::SessionSettings.format_unsupported(error);
    ApiError::Configuration(crate::config_rejection::ConfigRejection::new(
        &message, auth,
    ))
}

/// 将首步请求预检返回的 `LlmError` 映射为后台准入错误。
fn request_rejection(
    error: lattice_llm::LlmError,
    auth: Option<&lattice_llm::auth::AuthStore>,
) -> ApiError {
    match error {
        lattice_llm::LlmError::UnsupportedInput { message }
        | lattice_llm::LlmError::Config { message } => ApiError::Configuration(
            crate::config_rejection::ConfigRejection::new(&message, auth),
        ),
        lattice_llm::LlmError::RequestBudgetExceeded { message } => {
            ApiError::RequestBudgetExceeded(message)
        }
        other => ApiError::Internal(format!("构造本轮模型请求失败：{other}")),
    }
}

/// 后台接管与持久接受不同。这个句柄的回执被释放也不撤销后台责任。
#[cfg(any(test, feature = "test-utils"))]
pub fn start_turn(
    session: SessionApi,
    turn_id: TurnId,
    workspace: LocalWorkspaceRoot,
    request: RunTurnRequest,
) -> TurnExecution {
    start_execution(ExecutionInput {
        session,
        turn_id,
        workspace,
        request,
        prepared_model: None,
        prepared_settings: None,
        io: None,
        shutdown: Arc::default(),
        observer: Arc::default(),
    })
}

pub(crate) fn start_execution(mut input: ExecutionInput) -> TurnExecution {
    #[cfg(any(test, feature = "test-utils"))]
    let cancel_flag = input
        .request
        .cancel_flag
        .get_or_insert_with(Arc::default)
        .clone();
    #[cfg(not(any(test, feature = "test-utils")))]
    let _ = input.request.cancel_flag.get_or_insert_with(Arc::default);
    let (accepted, acceptance) = oneshot::channel();
    let (completed, completion) = oneshot::channel();
    tokio::spawn(async move {
        let mut accepted = Some(accepted);
        let turn_id = input.turn_id;
        let mut accepted_session = None;
        let result = std::panic::AssertUnwindSafe(execute_owned(
            input,
            &mut accepted,
            &mut accepted_session,
        ))
        .catch_unwind()
        .await
        .unwrap_or(Err(ApiError::WorkerFailed));
        if let (Some(sender), Err(error)) = (accepted.take(), &result) {
            let reply = match accepted_session {
                Some(session_id) => Ok(TurnAcceptance::ConfirmationUnknown {
                    turn_id,
                    session_id,
                    cause: confirmation_unknown_cause(error),
                }),
                None => Err(error.clone()),
            };
            let _ = sender.send(reply);
        }
        let _ = completed.send(result);
    });
    TurnExecution {
        acceptance,
        completion,
        #[cfg(any(test, feature = "test-utils"))]
        cancel_flag,
    }
}

fn confirmation_unknown_cause(error: &ApiError) -> lattice_ipc::RecoveryCause {
    match error {
        ApiError::WorkerFailed => lattice_ipc::RecoveryCause::WorkerFailed,
        ApiError::Store(store_error)
            if matches!(store_error.as_ref(), StoreError::WriteDisabled) =>
        {
            lattice_ipc::RecoveryCause::WriteDisabled
        }
        _ => lattice_ipc::RecoveryCause::CommitFailed,
    }
}

fn accept(sender: &mut Option<oneshot::Sender<Result<TurnAcceptance>>>, value: TurnAcceptance) {
    if let Some(sender) = sender.take() {
        let _ = sender.send(Ok(value));
    }
}

async fn execute_owned(
    input: ExecutionInput,
    accepted: &mut Option<oneshot::Sender<Result<TurnAcceptance>>>,
    accepted_session: &mut Option<SessionId>,
) -> Result<TurnCompletion> {
    let ExecutionInput {
        session,
        turn_id,
        workspace,
        request,
        prepared_model,
        prepared_settings,
        io,
        shutdown,
        observer,
    } = input;
    let project = workspace.project_path();
    if session
        .read(move |read| read.turn_node(turn_id))
        .await?
        .is_some()
    {
        return Err(ApiError::Conflict(RequestConflict::TurnIdUsed));
    }
    let session_id = request.session_id;
    let io = match io {
        Some(io) => io,
        None => CoordinatorStoreIo::acquire_api(session.clone(), session_id).await?,
    };
    let coordinator = TurnCoordinator::new(io, Arc::new(RandomIdSource));
    let (settings, settings_version) = match prepared_settings {
        Some(prepared) => prepared,
        None => {
            let expected = request.expected_settings;
            let check_project = project.clone();
            let (record, settings) = coordinator
                .io
                .read(move |read| {
                    let record = read.session(session_id)?;
                    let settings = read.session_settings(session_id)?;
                    Ok((record, settings))
                })
                .await?;
            if record.project_path != check_project {
                return Err(ApiError::Conflict(RequestConflict::BindingMismatch));
            }
            let version = settings.version()?;
            if let Some(expected) = expected
                && expected != version
            {
                return Err(ApiError::Conflict(RequestConflict::SettingsChanged));
            }
            if let Some(expected_pos) = request.expected_position
                && expected_pos != record.current
            {
                return Err(ApiError::Conflict(RequestConflict::PositionChanged));
            }
            (settings, version)
        }
    };
    let (target, model, precheck) = match prepared_model {
        Some(PreparedModel {
            resolved,
            auth,
            execution,
        }) => (resolved.target().clone(), execution, Some((resolved, auth))),
        None => match request.injected_llm() {
            Some((client, protocol, supported)) => {
                let chosen_model = require_settings_model(&settings, None)?;
                let policy = lattice_llm::EffortPolicy::Strict(settings.effort);
                let effort = lattice_llm::select_effort(&policy, &supported).map_err(|effort| {
                    prepare_rejection(
                        &lattice_llm::PrepareError::UnsupportedEffort {
                            model: chosen_model.clone(),
                            effort,
                        },
                        None,
                    )
                })?;
                let mut target = lattice_llm::ModelTarget::new(chosen_model);
                target.effort = effort;
                let origin = lattice_session::store::AttemptOrigin {
                    provider_id: target.model.provider().clone(),
                    protocol,
                };
                (
                    target,
                    super::saga::ModelExecution::Injected {
                        driver: Arc::new(lattice_agent::ModelStepDriver::new(
                            client,
                            coordinator.io.image_source(),
                        )),
                        origin,
                    },
                    None,
                )
            }
            None => {
                return Err(ApiError::BadRequest("prepared model required".into()));
            }
        },
    };
    if shutdown.load(Ordering::Acquire) {
        return Err(StoreError::WriteDisabled.into());
    }
    let turn_tools: Arc<dyn TurnTools> = Arc::from(
        request
            .tools
            .open_turn(session_id, &settings.node_names)
            .await?,
    );
    let config = super::live::freeze_config(&settings, &target, turn_tools.specs())?;
    let timeout = config.limits.timeout_secs;
    let accepted_at = chrono::Utc::now();
    let resolved_timezone = match &request.payload {
        TurnPayload::Submit { timezone, .. } => InputTimeZone::resolve(timezone.clone()),
        TurnPayload::Trigger { .. } => InputTimeZone::utc_fallback(),
    };
    let needs_trigger_precheck = matches!(&request.payload, TurnPayload::Trigger { .. });
    if precheck.is_some() || needs_trigger_precheck {
        let precheck_config = config.clone();
        let precheck_tz = resolved_timezone.clone();
        let pending_inputs: Vec<lattice_context::ContextInput> = match &request.payload {
            TurnPayload::Submit { inputs, .. } => inputs
                .iter()
                .map(|(channel, item)| item.clone().into_context_input(channel.clone()).0)
                .collect(),
            TurnPayload::Trigger { .. } => Vec::new(),
        };
        let chat = coordinator
            .io
            .read(move |read| {
                super::request::first_step_chat_request(
                    read,
                    session_id,
                    &precheck_config,
                    accepted_at,
                    &precheck_tz,
                    &pending_inputs,
                )
            })
            .await?;
        if let Some((resolved, auth)) = precheck {
            let check_result = tokio::task::spawn_blocking(move || {
                resolved
                    .check_request(&chat)
                    .map_err(|error| request_rejection(error, Some(&auth)))
            })
            .await
            .map_err(|error| ApiError::Internal(format!("构造本轮模型请求失败：{error}")))?;
            check_result?;
        }
    }
    if shutdown.load(Ordering::Acquire) {
        return Err(StoreError::WriteDisabled.into());
    }
    #[cfg(any(test, feature = "test-utils"))]
    {
        let gate = observer
            .before_accept
            .lock()
            .expect("before accept gate")
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.await.expect("release accept");
        }
    }
    let result = match request.payload {
        TurnPayload::Submit {
            trigger_channel,
            inputs,
            ..
        } => {
            coordinator
                .io
                .accept(AcceptTurn {
                    session_id,
                    turn_id,
                    project_path: project,
                    trigger_channel,
                    inputs,
                    config,
                    accepted_at,
                    timezone: resolved_timezone,
                    settings_version,
                    expected_position: request.expected_position,
                })
                .await
        }
        TurnPayload::Trigger { trigger_channel } => {
            coordinator
                .io
                .trigger(TriggerTurn {
                    session_id,
                    turn_id,
                    project_path: project,
                    trigger_channel,
                    config,
                    accepted_at,
                    settings_version,
                    expected_position: request.expected_position,
                })
                .await
        }
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            let error = match ApiError::from(error) {
                ApiError::Store(store_error) => match store_error.as_ref() {
                    StoreError::Conflict { .. } => ApiError::Conflict(RequestConflict::TurnIdUsed),
                    StoreError::BindingMismatch { .. } => {
                        ApiError::Conflict(RequestConflict::BindingMismatch)
                    }
                    StoreError::SettingsChanged { .. } => {
                        ApiError::Conflict(RequestConflict::SettingsChanged)
                    }
                    StoreError::PositionChanged { .. } => {
                        ApiError::Conflict(RequestConflict::PositionChanged)
                    }
                    _ => ApiError::Store(store_error),
                },
                other => other,
            };
            if error.outcome_unknown() {
                accept(
                    accepted,
                    TurnAcceptance::ConfirmationUnknown {
                        turn_id,
                        session_id,
                        cause: confirmation_unknown_cause(&error),
                    },
                );
            }
            return Err(error);
        }
    };
    if matches!(result, AcceptedTurn::Existing(_)) {
        return Err(ApiError::Conflict(RequestConflict::TurnIdUsed));
    }
    *accepted_session = Some(session_id);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout.as_secs());
    #[cfg(feature = "test-crash-barriers")]
    super::crash_barrier::hit(&coordinator.io, turn_id, "turn_accepted", None, None).await?;
    #[cfg(any(test, feature = "test-utils"))]
    let fail_read = {
        let gate = observer
            .accepted_read_failure
            .lock()
            .expect("accepted read gate")
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            release.await.expect("release accepted read");
            true
        } else {
            false
        }
    };
    let turn = coordinator
        .io
        .read(move |read| {
            #[cfg(any(test, feature = "test-utils"))]
            if fail_read {
                return Err(StoreError::Corruption {
                    table: "test".into(),
                    key: turn_id.to_string(),
                    detail: "注入接受后的读取失败".into(),
                });
            }
            read.turn_detail(session_id, turn_id)
        })
        .await?;
    accept(accepted, TurnAcceptance::Accepted { turn: turn.clone() });
    observer.emit(TurnEvent::TurnStarted {
        turn: TurnRef {
            session_id,
            turn_id,
        },
        input_nodes: turn.input_nodes.clone(),
        start_node: turn.start_node,
    });
    let detail = super::saga::run_coordinator_saga(
        &coordinator,
        turn_id,
        super::saga::LiveExecution {
            model,
            tools: turn_tools,
            observer,
            cancel: request.cancel_flag.expect("cancel carrier initialized"),
            shutdown,
            deadline,
            retry: settings.profile.retry,
        },
    )
    .await?;
    Ok(TurnCompletion::Closed(Box::new(detail)))
}

#[cfg(test)]
pub(crate) async fn run_turn(
    session: SessionApi,
    workspace: LocalWorkspaceRoot,
    request: RunTurnRequest,
) -> Result<RunTurnResult> {
    let id = TurnId::parse(&uuid::Uuid::new_v4().to_string()).expect("UUID v4");
    let execution = start_turn(session, id, workspace, request);
    execution
        .acceptance
        .await
        .map_err(|_| ApiError::WorkerFailed)??;
    let TurnCompletion::Closed(detail) = execution
        .completion
        .await
        .map_err(|_| ApiError::WorkerFailed)??;
    Ok(RunTurnResult {
        turn: TurnRef {
            session_id: detail.session_id,
            turn_id: id,
        },
        summary: detail.summary,
        usage: *detail.usage,
        steps: detail.steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_conversation::{Effort::Off, ModelRef};
    use lattice_session::{AgentName, RetryPolicy, TurnTimeout};

    #[tokio::test]
    async fn open_turn_receives_session_node_names() {
        use crate::turn::test_support::{happy_events, setup_with_events};

        #[derive(Default)]
        struct RecordingTools(std::sync::OnceLock<Vec<String>>);

        #[async_trait::async_trait]
        impl crate::ToolExecutor for RecordingTools {
            async fn open_turn(
                &self,
                session_id: SessionId,
                node_names: &[String],
            ) -> Result<Box<dyn TurnTools>> {
                self.0.set(node_names.to_vec()).unwrap();
                crate::turn::test_support::StaticTestTools::from_names(&[])
                    .open_turn(session_id, node_names)
                    .await
            }
        }

        let fixture = setup_with_events(happy_events(), &[]);
        fixture.update_settings(|settings| {
            settings.node_names = vec!["lancet".into(), "notes".into()];
        });
        let tools = Arc::new(RecordingTools::default());
        let mut request = fixture.request.clone();
        request.tools = tools.clone();
        fixture.run(request).await;
        assert_eq!(tools.0.get().unwrap().as_slice(), ["lancet", "notes"]);
    }

    #[test]
    fn admission_requires_model_and_attributes_unsupported_effort_to_session_settings() {
        let modeless = SessionSettings {
            node_names: vec![],
            profile: EffectiveProfile {
                agent_name: AgentName::parse("test").unwrap(),
                description: None,
                default_model: None,
                default_effort: None,
                timeout_secs: TurnTimeout::default(),
                retry: RetryPolicy::default(),
            },
            system_prompt: None,
            model: None,
            effort: None,
        };
        let Err(ApiError::Configuration(missing_model)) = require_settings_model(&modeless, None)
        else {
            panic!("模型为空的会话设置应在准入时返回配置拒绝");
        };
        let missing_text = missing_model.to_string();
        assert!(
            missing_text.contains("/model") && missing_text.contains("--model"),
            "缺少模型的拒绝应提示 /model 与 --model，实际为 {missing_text:?}"
        );

        let unsupported = lattice_llm::PrepareError::UnsupportedEffort {
            model: ModelRef::parse("openai/gpt-5").unwrap(),
            effort: Off,
        };
        let ApiError::Configuration(rejection) = prepare_rejection(&unsupported, None) else {
            panic!("预期配置拒绝");
        };
        let message = rejection.to_string();
        assert!(
            message.contains(&unsupported.to_string())
                && message.contains("(from session settings)"),
            "提交准入的档位拒绝必须归因为会话设置: {message}"
        );
    }

    #[test]
    fn request_rejection_maps_unsupported_input_budget_config_and_other_errors() {
        use lattice_ipc::{LocalError, LocalErrorKind};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("创建临时凭据目录");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("设置凭据目录权限");
        let auth = lattice_llm::auth::AuthStore::new(dir.path().to_path_buf());
        auth.set("openai", "secret-token-value")
            .expect("写入测试凭据");

        let unsupported_msg = "模型 local/text-only 不支持图片输入";
        let ApiError::Configuration(unsupported) = request_rejection(
            lattice_llm::LlmError::UnsupportedInput {
                message: unsupported_msg.into(),
            },
            Some(&auth),
        ) else {
            panic!("UnsupportedInput 必须映射为配置拒绝");
        };
        assert_eq!(unsupported.to_string(), unsupported_msg);
        let local_unsupported = LocalError::from(ApiError::Configuration(unsupported));
        assert_eq!(local_unsupported.kind, LocalErrorKind::BadRequest);
        assert_eq!(local_unsupported.message, unsupported_msg);

        let budget_msg = "请求体超过本地预算";
        let ApiError::RequestBudgetExceeded(mapped_budget) = request_rejection(
            lattice_llm::LlmError::RequestBudgetExceeded {
                message: budget_msg.into(),
            },
            Some(&auth),
        ) else {
            panic!("RequestBudgetExceeded 必须映射为 ApiError::RequestBudgetExceeded");
        };
        assert_eq!(mapped_budget, budget_msg);

        let ApiError::Configuration(redacted_cfg) = request_rejection(
            lattice_llm::LlmError::Config {
                message: "配置错误携带 secret-token-value".into(),
            },
            Some(&auth),
        ) else {
            panic!("Config 必须映射为配置拒绝");
        };
        assert_eq!(redacted_cfg.to_string(), "配置错误携带 [REDACTED]");

        let ApiError::Internal(internal_msg) = request_rejection(
            lattice_llm::LlmError::Other("未知投影失败".into()),
            Some(&auth),
        ) else {
            panic!("其他 LlmError 必须映射为内部错误");
        };
        assert!(
            internal_msg.contains("构造本轮模型请求失败"),
            "内部错误应包含中文失败说明：{internal_msg}"
        );
    }
}
