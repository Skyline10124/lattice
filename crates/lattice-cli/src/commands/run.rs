// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0
//! CLI 消费提交回执与会话视图，执行与取消交接由 LocalTurn 管理。
use anyhow::Result;
use lattice_local::*;
use std::io::Write;

#[derive(Default)]
struct RunRenderState {
    target: Option<TurnId>,
    summary: Option<TurnSummary>,
    head: Option<SessionHead>,
    receipt: Option<SubmissionReceipt>,
    cancel: Option<(CancelStatus, Option<LocalError>)>,
    failed: bool,
    attempt_text: std::collections::BTreeMap<(NodeId, u32), String>,
    node_has_output: std::collections::BTreeSet<NodeId>,
    printed_stopped: std::collections::BTreeSet<(NodeId, u32)>,
    retries: std::collections::BTreeSet<(NodeId, u32)>,
    results: std::collections::BTreeSet<InvocationId>,
    steps: std::collections::BTreeMap<NodeId, StepDetail>,
    newline: bool,
}
/// 将持久正文补齐到已输出前缀；同一步的不同请求各自成段。
fn append_attempt_text(
    state: &mut RunRenderState,
    node: NodeId,
    attempt: u32,
    text: &str,
    out: &mut impl Write,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let printed = state.attempt_text.entry((node, attempt)).or_default();
    if printed.is_empty() && state.node_has_output.contains(&node) {
        if state.newline {
            writeln!(out)?;
            state.newline = false;
        }
        writeln!(out)?;
    }
    if let Some(rest) = text.strip_prefix(printed.as_str()) {
        if !rest.is_empty() {
            write!(out, "{rest}")?;
            state.newline = !rest.ends_with('\n');
        }
    } else if printed != text {
        if state.newline {
            writeln!(out)?;
        }
        write!(out, "{text}")?;
        state.newline = !text.ends_with('\n');
    }
    *printed = text.to_owned();
    state.node_has_output.insert(node);
    Ok(())
}

fn render_update(
    update: &LocalUpdate,
    state: &mut RunRenderState,
    out: &mut impl Write,
    err: &mut impl Write,
    verbose: bool,
    json: bool,
) -> Result<()> {
    match update {
        LocalUpdate::Submit {
            update: SubmissionUpdate::Receipt(receipt),
        } => state.receipt = Some(receipt.clone()),
        LocalUpdate::Head(head) => {
            if head.diagnostic.is_some() && state.target.is_none_or(|id| head.turn_id == Some(id)) {
                state.failed = true;
            }
            state.head = Some(head.clone());
        }
        LocalUpdate::Entry { entry } => {
            if let ConversationEntry::Step {
                node,
                step,
                summary,
                ..
            } = entry.as_ref()
            {
                state.steps.insert(*node, step.clone());
                if let Some(summary) = summary {
                    state.summary = Some(summary.clone());
                }
            }
        }
        LocalUpdate::Cancel { status, error, .. } => state.cancel = Some((*status, error.clone())),
        LocalUpdate::Connection { .. } | LocalUpdate::Error { .. } => state.failed = true,
        _ => {}
    }
    if json {
        writeln!(out, "{}", serde_json::to_string(update)?)?;
        out.flush()?;
        return Ok(());
    }
    match update {
        LocalUpdate::Submit {
            update:
                SubmissionUpdate::Sending {
                    turn_id,
                    session_id,
                    ..
                },
        } => writeln!(err, "session {session_id} turn {turn_id}: sending")?,
        LocalUpdate::Submit {
            update: SubmissionUpdate::Receipt(receipt),
        } => match &receipt.result {
            SubmissionResult::Accepted { .. } => writeln!(
                err,
                "turn {}: accepted{}",
                receipt.turn_id,
                if receipt.recovered {
                    " (recovered)"
                } else {
                    ""
                }
            )?,
            SubmissionResult::Rejected { error } => {
                writeln!(err, "turn {}: rejected", receipt.turn_id)?;
                render_human_error(&serde_json::to_value(error)?, err)?;
            }
            SubmissionResult::NotAccepted => {
                writeln!(err, "turn {}: not accepted", receipt.turn_id)?
            }
            SubmissionResult::Unknown { error } => writeln!(
                err,
                "turn {}: acceptance unknown{}",
                receipt.turn_id,
                error
                    .as_ref()
                    .map_or_else(String::new, |e| format!(": {}", e.message))
            )?,
        },
        LocalUpdate::Text(text) => {
            for segment in &text.segments {
                match segment {
                    TextSegment::Text { text: chunk } if !chunk.is_empty() => {
                        let printed = state
                            .attempt_text
                            .entry((text.node, text.attempt))
                            .or_default();
                        if printed.is_empty() && state.node_has_output.contains(&text.node) {
                            if state.newline {
                                writeln!(out)?;
                            }
                            writeln!(out)?;
                        }
                        write!(out, "{chunk}")?;
                        printed.push_str(chunk);
                        state.newline = !chunk.ends_with('\n');
                        state.node_has_output.insert(text.node);
                    }
                    TextSegment::Reasoning { text } if verbose => {
                        writeln!(err, "reasoning: {text}")?
                    }
                    _ => {}
                }
            }
        }
        LocalUpdate::Entry { entry } => {
            if let ConversationEntry::Step {
                node,
                step,
                reply,
                retries,
                ..
            } = entry.as_ref()
            {
                for attempt in &step.attempts {
                    if let AttemptEndDetail::Stopped {
                        partial_text: Some(partial),
                        ..
                    } = &attempt.end
                        && state.printed_stopped.insert((*node, attempt.attempt))
                    {
                        append_attempt_text(state, *node, attempt.attempt, partial, out)?;
                        if state.newline {
                            writeln!(out)?;
                            state.newline = false;
                        }
                        out.flush()?;
                        writeln!(
                            err,
                            "提示：第 {} 次请求已中断，回复不完整",
                            attempt.attempt.saturating_add(1)
                        )?;
                    }
                }
                if verbose {
                    for retry in retries {
                        if state.retries.insert((*node, retry.attempt)) {
                            writeln!(
                                err,
                                "{}: {} (retry after {} ms)",
                                level(&retry.notice.level),
                                retry.notice.text,
                                retry.delay_ms
                            )?;
                        }
                    }
                }
                if let Some(content) = reply {
                    let ended = step.progress.is_closed()
                        || state.head.as_ref().is_some_and(|head| {
                            !head.owner || head.turn_id != Some(step.key.turn_id)
                        });
                    let final_text = content
                        .assistant
                        .parts
                        .iter()
                        .filter_map(|part| match &part.semantic {
                            MessageSemantic::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    let completed_attempt =
                        step.attempts.last().map_or(0, |attempt| attempt.attempt);
                    append_attempt_text(state, *node, completed_attempt, &final_text, out)?;
                    // 运行中的 Registered/Started 只是进度；推定结果只在执行结束后呈现。
                    for (result, slot) in content.results.iter().zip(&step.slots) {
                        if (ended || matches!(slot.progress, SlotState::Terminal { .. }))
                            && state.results.insert(result.invocation_id)
                        {
                            writeln!(
                                err,
                                "tool {} {}",
                                result.name,
                                serde_json::to_string(&result.payload)?
                            )?;
                        }
                    }
                }
            }
        }
        LocalUpdate::Head(head) => {
            if let Some(error) = &head.diagnostic {
                writeln!(err, "execution diagnostic: {}", error.message)?;
            }
        }
        LocalUpdate::Cancel {
            turn_id,
            status,
            error,
            ..
        } => {
            writeln!(
                err,
                "turn {turn_id}: cancel {}",
                match status {
                    CancelStatus::Taken => "taken; the durable outcome is still to be queried",
                    CancelStatus::NotTaken => "not taken; background work may still exist",
                    CancelStatus::Unknown => "unknown",
                    CancelStatus::Pending => "pending",
                    CancelStatus::Moot => "moot",
                }
            )?;
            if let Some(error) = error {
                writeln!(err, "cancel diagnostic: turn {turn_id}: {}", error.message)?;
            }
        }
        LocalUpdate::Connection { status } => match status {
            ConnectionStatus::Eof => writeln!(err, "observation ended; query the original TurnId")?,
            ConnectionStatus::Idle => {
                writeln!(err, "observation timed out; query the original TurnId")?
            }
            ConnectionStatus::Error(error) => {
                writeln!(err, "observation error: {}", error.message)?
            }
        },
        LocalUpdate::Configure { session_id, result } => match result {
            ConfigureResult::Configured {
                adjustment: Some(adjustment),
                ..
            } => writeln!(
                err,
                "session {session_id}: reasoning effort adjusted from {} to {}",
                effort_label(adjustment.from),
                effort_label(adjustment.to),
            )?,
            ConfigureResult::Unknown { error } => writeln!(
                err,
                "session {session_id}: configuration outcome unknown{}",
                error
                    .as_ref()
                    .map_or_else(String::new, |e| format!(": {}", e.message))
            )?,
            ConfigureResult::Configured {
                adjustment: None, ..
            }
            | ConfigureResult::Rejected { .. } => {}
        },
        LocalUpdate::Error { error } => writeln!(err, "error: {}", error.message)?,
    }
    out.flush()?;
    err.flush()?;
    Ok(())
}
fn effort_label(effort: Option<lattice_local::Effort>) -> &'static str {
    effort.map_or("none", lattice_local::Effort::as_str)
}
pub async fn run_session_prompt(
    api: &LocalClient,
    args: super::session::SendArgs,
    verbose: bool,
    json: bool,
) -> Result<std::process::ExitCode> {
    run_session_prompt_with_io(
        api,
        args,
        verbose,
        json,
        None,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

pub async fn run_session_trigger(
    api: &LocalClient,
    args: super::session::TriggerArgs,
    verbose: bool,
    json: bool,
) -> Result<std::process::ExitCode> {
    run_session_trigger_with_io(
        api,
        args,
        verbose,
        json,
        None,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

async fn prepare_workspace_or_interrupt(
    workspace_override: Option<std::path::PathBuf>,
    signal: &mut tokio::signal::unix::Signal,
) -> Option<std::result::Result<std::path::PathBuf, LocalError>> {
    let prepare = async {
        if let Some(path) = workspace_override {
            return Ok::<_, LocalError>(path);
        }
        std::env::current_dir().map_err(|_| {
            LocalError::new(
                LocalErrorKind::Internal,
                "operation failed; inspect durable state",
            )
        })
    };
    tokio::select! {
        biased;
        _ = signal.recv() => None,
        result = prepare => Some(result),
    }
}

#[allow(clippy::too_many_arguments)]
async fn configure_session_if_needed(
    api: &LocalClient,
    configure_session: Option<ConfigureSession>,
    workspace: &std::path::Path,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
    effort: Option<Effort>,
    node_names: Option<Vec<String>>,
    turn_id: TurnId,
    signal: &mut tokio::signal::unix::Signal,
    state: &mut RunRenderState,
    out: &mut impl Write,
    err: &mut impl Write,
    verbose: bool,
    json: bool,
) -> Result<std::result::Result<Option<SessionHead>, std::process::ExitCode>> {
    let Some(session) = configure_session else {
        return Ok(Ok(None));
    };
    let session_id = session.id();
    let configure_req = ConfigureRequest {
        session,
        workspace: workspace.to_path_buf(),
        agent,
        model,
        effort,
        node_names,
    };
    let configure_result = configure_once_or_interrupt(api, configure_req, signal).await;
    render_update(
        &LocalUpdate::Configure {
            session_id,
            result: configure_result.clone(),
        },
        state,
        out,
        err,
        verbose,
        json,
    )?;
    match configure_result {
        ConfigureResult::Configured { head, .. } => Ok(Ok(Some(head))),
        ConfigureResult::Rejected { error } => Ok(Err(finish_submit_receipt(
            turn_id,
            SubmissionResult::Rejected { error },
            state,
            out,
            err,
            verbose,
            json,
        )?)),
        ConfigureResult::Unknown { .. } => Ok(Err(finish_submit_receipt(
            turn_id,
            SubmissionResult::NotAccepted,
            state,
            out,
            err,
            verbose,
            json,
        )?)),
    }
}

pub(super) async fn run_session_prompt_with_io(
    api: &LocalClient,
    args: super::session::SendArgs,
    verbose: bool,
    json: bool,
    workspace_override: Option<std::path::PathBuf>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<std::process::ExitCode> {
    let session_id = match &args.session_id {
        Some(prefix) => api.resolve_session(prefix).await?.session_id,
        None => lattice_local::new_session_id(),
    };
    let id = lattice_local::new_turn_id();
    let mut state = RunRenderState::default();
    render_update(
        &LocalUpdate::Submit {
            update: SubmissionUpdate::Sending {
                turn_id: id,
                session_id,
            },
        },
        &mut state,
        out,
        err,
        verbose,
        json,
    )?;
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let workspace = match prepare_workspace_or_interrupt(workspace_override, &mut signal).await {
        Some(Ok(value)) => value,
        result => {
            let result = match result {
                Some(Err(error)) => SubmissionResult::Rejected { error },
                _ => SubmissionResult::NotAccepted,
            };
            return finish_submit_receipt(id, result, &mut state, out, err, verbose, json);
        }
    };
    let mut planned_refs = Vec::new();
    let mut plan_parts = Vec::new();
    if let Some(text) = &args.prompt {
        plan_parts.push(UserInputPart::Text { text: text.clone() });
    }
    for (index, path) in args.images.iter().enumerate() {
        let image = match lattice_local::image_file_ref(index + 1, path) {
            Ok(image) => image,
            Err(error) => {
                return finish_submit_receipt(
                    id,
                    SubmissionResult::Rejected { error },
                    &mut state,
                    out,
                    err,
                    verbose,
                    json,
                );
            }
        };
        planned_refs.push(image);
        plan_parts.push(UserInputPart::Image { image });
    }
    let channel = args.channel;
    let timezone = CallerTimeZone::detect_client();
    let plan = PlannedTurnRequest::single(
        id,
        session_id,
        workspace.clone(),
        channel.clone(),
        plan_parts,
        None,
        args.expected_position,
    )
    .with_timezone(timezone.clone());
    if let Err(error) = lattice_local::check_turn_plan(&plan) {
        return finish_submit_receipt(
            id,
            SubmissionResult::Rejected { error },
            &mut state,
            out,
            err,
            verbose,
            json,
        );
    }
    let configure_session = if args.session_id.is_none() {
        Some(ConfigureSession::New(session_id))
    } else if args.nodes.is_some()
        || args.agent.is_some()
        || args.model.is_some()
        || args.effort.is_some()
    {
        Some(ConfigureSession::Existing(session_id))
    } else {
        None
    };
    if let Err(exit_code) = configure_session_if_needed(
        api,
        configure_session,
        &workspace,
        args.agent,
        args.model,
        args.effort,
        args.nodes,
        id,
        &mut signal,
        &mut state,
        out,
        err,
        verbose,
        json,
    )
    .await?
    {
        return Ok(exit_code);
    }
    let mut parts = Vec::new();
    if let Some(text) = args.prompt {
        parts.push(UserInputPart::Text { text });
    }
    for (index, (path, expected)) in args.images.iter().zip(&planned_refs).enumerate() {
        match lattice_local::read_verified_image(index + 1, path, expected) {
            Ok(bytes) => parts.push(UserInputPart::Image { image: bytes }),
            Err(error) => {
                return finish_submit_receipt(
                    id,
                    SubmissionResult::Rejected { error },
                    &mut state,
                    out,
                    err,
                    verbose,
                    json,
                );
            }
        }
    }
    let request = TurnRequest::single(
        id,
        session_id,
        workspace,
        channel,
        parts,
        None,
        args.expected_position,
    )
    .with_timezone(timezone);
    let turn = api.start_turn(request);
    consume(turn, None, state, verbose, json, signal, out, err).await
}

pub(super) async fn run_session_trigger_with_io(
    api: &LocalClient,
    args: super::session::TriggerArgs,
    verbose: bool,
    json: bool,
    workspace_override: Option<std::path::PathBuf>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<std::process::ExitCode> {
    let session_id = match SessionId::parse(&args.session_id) {
        Ok(id) => id,
        Err(_) => api.resolve_session(&args.session_id).await?.session_id,
    };
    let id = lattice_local::new_turn_id();
    let mut state = RunRenderState::default();
    render_update(
        &LocalUpdate::Submit {
            update: SubmissionUpdate::Sending {
                turn_id: id,
                session_id,
            },
        },
        &mut state,
        out,
        err,
        verbose,
        json,
    )?;
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let workspace = match prepare_workspace_or_interrupt(workspace_override, &mut signal).await {
        Some(Ok(value)) => value,
        result => {
            let result = match result {
                Some(Err(error)) => SubmissionResult::Rejected { error },
                _ => SubmissionResult::NotAccepted,
            };
            return finish_submit_receipt(id, result, &mut state, out, err, verbose, json);
        }
    };
    let configure_session = if args.agent.is_some() || args.model.is_some() || args.effort.is_some()
    {
        Some(ConfigureSession::Existing(session_id))
    } else {
        None
    };
    let expected_settings = match configure_session_if_needed(
        api,
        configure_session,
        &workspace,
        args.agent,
        args.model,
        args.effort,
        None,
        id,
        &mut signal,
        &mut state,
        out,
        err,
        verbose,
        json,
    )
    .await?
    {
        Ok(Some(head)) => Some(head.settings_version),
        Ok(None) => None,
        Err(exit_code) => return Ok(exit_code),
    };
    let request = TriggerRequest {
        turn_id: id,
        session: session_id,
        workspace,
        trigger_channel: args.channel,
        expected_settings,
        expected_position: args.expected_position,
    };
    let turn = api.start_trigger(request);
    consume(turn, None, state, verbose, json, signal, out, err).await
}

fn finish_submit_receipt(
    turn_id: TurnId,
    result: SubmissionResult,
    state: &mut RunRenderState,
    out: &mut impl Write,
    err: &mut impl Write,
    verbose: bool,
    json: bool,
) -> Result<std::process::ExitCode> {
    let code = receipt_exit(&result);
    render_update(
        &LocalUpdate::Submit {
            update: SubmissionUpdate::Receipt(SubmissionReceipt {
                turn_id,
                result,
                recovered: false,
            }),
        },
        state,
        out,
        err,
        verbose,
        json,
    )?;
    Ok(code)
}
async fn configure_once_or_interrupt(
    api: &LocalClient,
    request: ConfigureRequest,
    signal: &mut tokio::signal::unix::Signal,
) -> ConfigureResult {
    let outcome = tokio::select! {
        biased;
        _ = signal.recv() => return ConfigureResult::Unknown { error: None },
        outcome = api.configure_once(request) => outcome,
    };
    match outcome {
        ConfigureOutcome::Configured(reply) => ConfigureResult::Configured {
            head: reply.head,
            adjustment: reply.adjustment,
        },
        ConfigureOutcome::Rejected(error) => ConfigureResult::Rejected { error },
        ConfigureOutcome::Unknown(error) => ConfigureResult::Unknown { error: Some(error) },
    }
}
pub(super) async fn follow_with_output(
    api: &LocalClient,
    detail: TurnDetail,
    verbose: bool,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<std::process::ExitCode> {
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    consume(
        api.follow_turn(detail.clone()),
        Some((api.clone(), detail)),
        RunRenderState::default(),
        verbose,
        json,
        signal,
        out,
        err,
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn consume(
    mut turn: LocalTurn,
    fallback: Option<(LocalClient, TurnDetail)>,
    mut state: RunRenderState,
    verbose: bool,
    json: bool,
    mut signal: tokio::signal::unix::Signal,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<std::process::ExitCode> {
    state.target = turn.turn_id();
    let mut interrupted = false;
    let mut buffered = Vec::new();
    let mut body = fallback.is_none();
    let mut sending_printed = body;
    loop {
        tokio::select! {biased;
            _=signal.recv()=>{if interrupted{state.failed=true;break;}interrupted=true;turn.cancel();}
            update=turn.next()=>{
                let Some(update)=update else{break};
                if matches!(update,LocalUpdate::Submit{update:SubmissionUpdate::Sending{..}}) {if sending_printed{continue;}sending_printed=true;}
                if !body {
                    // 中途退回也会给出本轮的部分条目；收到带结局的最后一步后才能输出正文。
                    if matches!(&update,LocalUpdate::Entry{entry} if matches!(entry.as_ref(),ConversationEntry::Step{summary:Some(_),..})) {body=true;for update in buffered.drain(..){render_update(&update,&mut state,out,err,verbose,json)?;}}
                    else if matches!(&update,LocalUpdate::Connection{..}|LocalUpdate::Error{..}) {state.failed=true;}
                    if !body {buffered.push(update);continue;}
                }
                render_update(&update,&mut state,out,err,verbose,json)?;
            }
        }
    }
    let report = turn.detach().await;
    // 退出码依据已经输出的唯一回执；迟到结果仍可通过视图呈现。
    if state.receipt.is_none()
        && let Some(receipt) = report.submission
    {
        render_update(
            &LocalUpdate::Submit {
                update: SubmissionUpdate::Receipt(receipt),
            },
            &mut state,
            out,
            err,
            verbose,
            json,
        )?;
    }
    if let Some(status @ (CancelStatus::Taken | CancelStatus::NotTaken | CancelStatus::Unknown)) =
        report.cancel
        && state.cancel.as_ref() != Some(&(status, report.cancel_error.clone()))
    {
        render_update(
            &LocalUpdate::Cancel {
                turn_id: report.turn_id.expect("cancel identity"),
                status,
                owned: match status {
                    CancelStatus::Taken => Some(true),
                    CancelStatus::NotTaken => Some(false),
                    _ => None,
                },
                error: report.cancel_error,
            },
            &mut state,
            out,
            err,
            verbose,
            json,
        )?;
    }
    if !body {
        if state.failed {
            for update in buffered {
                render_update(&update, &mut state, out, err, verbose, json)?;
            }
        } else if let Some((api, initial)) = fallback {
            // 打开视图前的详情可能仍在途；缺少最后一步时只交付重新查询的持久结局。
            let detail = api.wait_for_turn(initial.turn_id).await?;
            if json {
                writeln!(out, "{}", serde_json::to_string(&detail)?)?;
            } else {
                write!(out, "{}", super::session::render_turn(&detail))?;
            }
            return Ok(summary_exit(Some(&detail.summary)));
        }
    }
    if state.summary.is_none() {
        state.summary = report.summary;
    }
    if !json {
        finish_human(&state, out, err, verbose)?;
    }
    if state.failed {
        return Ok(std::process::ExitCode::from(1));
    }
    if let Some(receipt) = state.receipt.as_ref()
        && !matches!(receipt.result, SubmissionResult::Accepted { .. })
    {
        return Ok(receipt_exit(&receipt.result));
    }
    Ok(summary_exit(state.summary.as_ref()))
}
fn summary_exit(summary: Option<&TurnSummary>) -> std::process::ExitCode {
    std::process::ExitCode::from(match summary.map(|s| &s.outcome) {
        Some(PublicTurnOutcome::Completed) => 0,
        Some(PublicTurnOutcome::Cancelled) => 2,
        _ => 1,
    })
}
fn receipt_exit(result: &SubmissionResult) -> std::process::ExitCode {
    match result {
        SubmissionResult::Rejected { error } => std::process::ExitCode::from(match error.kind {
            LocalErrorKind::BadRequest | LocalErrorKind::NotFound | LocalErrorKind::Conflict => 2,
            _ => 1,
        }),
        _ => std::process::ExitCode::from(1),
    }
}
fn level(level: &NoticeLevel) -> &'static str {
    match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warn => "warn",
        NoticeLevel::Error => "error",
    }
}
fn finish_human(
    state: &RunRenderState,
    out: &mut impl Write,
    err: &mut impl Write,
    verbose: bool,
) -> Result<()> {
    if state.newline {
        writeln!(out)?;
    }
    if let Some(summary) = &state.summary {
        write!(
            err,
            "{}",
            match summary.outcome {
                PublicTurnOutcome::Completed => "completed",
                PublicTurnOutcome::Failed => "failed",
                PublicTurnOutcome::Cancelled => "cancelled",
            }
        )?;
        if let Some(notice) = &summary.notice {
            write!(err, " {}: {}", level(&notice.level), notice.text)?;
        }
        writeln!(err)?;
    }
    if verbose {
        if let Some(head) = &state.head {
            writeln!(err, "session: {}", head.session_id)?;
        }
        let usage = lattice_local::UsageSummary::from_attempts(
            state
                .steps
                .values()
                .flat_map(|step| &step.attempts)
                .map(|attempt| (attempt.usage, attempt.usage_kind, attempt.cost)),
        );
        writeln!(err, "usage: {}", serde_json::to_string(&usage)?)?;
        if !state.results.is_empty() {
            writeln!(err, "tools: {} results", state.results.len())?;
        }
    }
    out.flush()?;
    err.flush()?;
    Ok(())
}
fn error_record(error: &anyhow::Error) -> (u8, serde_json::Value) {
    let local = error.downcast_ref::<LocalError>().cloned();
    let code = match local.as_ref().map(|e| e.kind) {
        Some(LocalErrorKind::BadRequest | LocalErrorKind::NotFound | LocalErrorKind::Conflict) => 2,
        _ => 1,
    };
    let record = match local {
        Some(error) => {
            let mut value = serde_json::to_value(error).expect("local error");
            value["type"] = serde_json::json!("error");
            value
        }
        None => {
            serde_json::json!({"type":"error","kind":"internal","message":"command failed; inspect configuration and durable state"})
        }
    };
    (code, record)
}
pub(super) fn render_human_error(value: &serde_json::Value, err: &mut impl Write) -> Result<()> {
    writeln!(
        err,
        "error: {}",
        value["message"].as_str().unwrap_or("command failed")
    )?;
    if !value["store"].is_null() {
        writeln!(err, "{}", value["store"])?;
        if let Ok(store) = serde_json::from_value(value["store"].clone())
            && let Some(hint) = lattice_local::store_diagnostic_hint(&store)
        {
            writeln!(err, "{hint}")?;
        }
    }
    Ok(())
}
pub fn report_error(error: &anyhow::Error, json: bool) -> std::process::ExitCode {
    let (code, value) = error_record(error);
    if json {
        let _ = writeln!(std::io::stdout(), "{value}");
    } else {
        let _ = render_human_error(&value, &mut std::io::stderr());
    }
    std::process::ExitCode::from(code)
}
#[cfg(test)]
fn submission_error(error: LocalError) -> anyhow::Error {
    anyhow::Error::new(error).context("Turn submission")
}
#[cfg(test)]
#[path = "config_error_tests.rs"]
mod config_error_tests;
#[cfg(test)]
#[path = "run_ipc_tests.rs"]
mod ipc_tests;
#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
