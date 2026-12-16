// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;

/// 上游先脱敏；本函数仅按 Unicode 字符数执行持久诊断上限。
pub fn bound_provider_diagnostic(already_redacted: &str) -> String {
    already_redacted
        .chars()
        .take(MAX_PROVIDER_ERROR_CHARS)
        .collect()
}

pub fn prepare_terminal(binding: &InvocationBinding, reply: ToolReply) -> InvocationTerminal {
    let payload = match reply {
        ToolReply::Succeeded(value) => {
            let bytes = lattice_conversation::canonical_json(&value);
            let digest = lattice_conversation::tool_content_digest(&bytes);
            let byte_length = bytes.len() as u64;
            ResultPayload::Succeeded(if bytes.len() > MAX_TOOL_CONTENT_BYTES {
                SuccessContent::OutputTooLarge {
                    digest,
                    byte_length,
                }
            } else {
                SuccessContent::Json {
                    value,
                    digest,
                    byte_length,
                }
            })
        }
        ToolReply::Failed(error) => ResultPayload::Failed(error),
        ToolReply::Cancelled => ResultPayload::Cancelled,
        ToolReply::Deadline => ResultPayload::Deadline,
        ToolReply::Indeterminate => ResultPayload::Indeterminate(IndeterminateCause::Reported),
    };
    InvocationTerminal {
        result: StoredToolResult {
            invocation_id: binding.invocation_id,
            name: binding.identity.method.clone(),
            payload,
        },
    }
}

/// 只有执行器返回成功或失败时才继续下一调用；其余结局停止后续分发。
pub fn stops_batch(payload: &ResultPayload) -> bool {
    !matches!(
        payload,
        ResultPayload::Succeeded(_) | ResultPayload::Failed(_)
    )
}

/// 槽位自身决定的停止原因。NotExecuted 与 NoResult 不带原因，由 Step 的外部停止说明。
fn own_stop(binding: &InvocationBinding, payload: &ResultPayload) -> Option<StopCause> {
    match payload {
        ResultPayload::Cancelled => Some(StopCause::Cancelled),
        ResultPayload::Deadline => Some(StopCause::Deadline),
        ResultPayload::Indeterminate(IndeterminateCause::Reported) => {
            Some(StopCause::InvocationIndeterminate {
                invocation_id: binding.invocation_id,
            })
        }
        _ => None,
    }
}

/// 按对照表从槽位 `progress` 给出工具结果。
pub fn resolve_slot(slot: &InvocationSlot) -> StoredToolResult {
    match &slot.progress {
        SlotProgress::Registered => StoredToolResult {
            invocation_id: slot.binding.invocation_id,
            name: slot.binding.identity.method.clone(),
            payload: ResultPayload::NotExecuted,
        },
        SlotProgress::Started => StoredToolResult {
            invocation_id: slot.binding.invocation_id,
            name: slot.binding.identity.method.clone(),
            payload: ResultPayload::Indeterminate(IndeterminateCause::NoResult),
        },
        SlotProgress::Terminal { result } => result.clone(),
    }
}

/// 按对照表从尝试 `progress` 给出终态与诊断。
pub fn resolve_attempt(attempt: &AttemptRecord) -> (AttemptEnd, AttemptDiagnostic) {
    match &attempt.progress {
        AttemptProgress::Sent => (
            AttemptEnd::Stopped {
                partial_text: None,
                cause: StopCause::ProcessExit,
            },
            AttemptDiagnostic::default(),
        ),
        AttemptProgress::Ended { end, diagnostic } => (end.clone(), diagnostic.clone()),
    }
}

/// 按片段顺序返回第一个由槽位自身决定的停止原因。
pub fn first_stopping_cause(slots: &[InvocationSlot]) -> Result<Option<StopCause>> {
    Ok(slots
        .iter()
        .find_map(|s| own_stop(&s.binding, &resolve_slot(s).payload)))
}

/// Step 的停止原因：槽位自身的停止优先；否则取关闭 Step 的外部停止。
/// 所有槽位都返回成功或失败时，只有进程退出能让 Step 停下；取消或 Deadline 应先以 Continue 关闭，
/// 再在同一事务预留并停止下一步，此时返回 `None`。
pub fn step_stop_cause(slots: &[InvocationSlot], stop: DispatchStop) -> Result<Option<StopCause>> {
    if let Some(cause) = first_stopping_cause(slots)? {
        return Ok(Some(cause));
    }
    let unfinished = slots.iter().any(|s| stops_batch(&resolve_slot(s).payload));
    Ok((unfinished || stop == DispatchStop::ProcessExit).then(|| stop.into()))
}

/// 按对照表从 Step 的 `progress` 与槽位给出结束方式。
pub fn resolve_step(progress: &StepProgress, slots: &[InvocationSlot]) -> Result<StepEnd> {
    match progress {
        StepProgress::Reserved | StepProgress::Requesting => Ok(StepEnd::Stop {
            cause: StopCause::ProcessExit,
        }),
        StepProgress::Executing => Ok(StepEnd::Stop {
            cause: step_stop_cause(slots, DispatchStop::ProcessExit)?
                .unwrap_or(StopCause::ProcessExit),
        }),
        StepProgress::Closed { end } => Ok(end.clone()),
    }
}

pub(super) fn usage<'a>(attempts: impl IntoIterator<Item = &'a AttemptRecord>) -> UsageSummary {
    UsageSummary::from_attempts(
        attempts
            .into_iter()
            .map(|attempt| (attempt.usage, attempt.usage_kind, attempt.cost)),
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FinishContent {
    pub has_text: bool,
    pub has_reasoning: bool,
}

impl FinishContent {
    pub(super) fn from_message<S: lattice_conversation::ToolCallState>(
        message: &lattice_conversation::NativeMessage<S>,
    ) -> Self {
        let mut content = Self::default();
        for part in &message.parts {
            match &part.semantic {
                lattice_conversation::MessageSemantic::Text { text } if !text.is_empty() => {
                    content.has_text = true;
                }
                lattice_conversation::MessageSemantic::Reasoning { .. } => {
                    content.has_reasoning = true;
                }
                _ => {}
            }
        }
        content
    }
}

fn finish_outcome(
    step_ordinal: u32,
    finish_reason: Option<&lattice_conversation::FinishReason>,
    content: FinishContent,
) -> (PublicTurnOutcome, Option<Notice>) {
    use lattice_conversation::FinishReasonKind;
    let kind = finish_reason.map(|reason| reason.kind());
    let text = match kind {
        Some(FinishReasonKind::ContentFilter) => "模型回复已被内容过滤拦截".into(),
        Some(FinishReasonKind::Refusal) => "模型已拒绝回答".into(),
        Some(FinishReasonKind::Length) => {
            if content.has_text {
                "模型达到输出上限，回复已截断".into()
            } else {
                "模型达到输出上限，未生成正文".into()
            }
        }
        Some(FinishReasonKind::ContextWindowExceeded) => {
            if content.has_text {
                "模型上下文窗口已满，回复已截断".into()
            } else {
                "模型上下文窗口已满，未生成正文".into()
            }
        }
        Some(FinishReasonKind::Incomplete) => {
            if content.has_text {
                "模型回复未完整结束".into()
            } else {
                "模型回复未完整结束，未生成正文".into()
            }
        }
        Some(FinishReasonKind::Other) => {
            let raw = finish_reason.expect("Other 类别必有结束原因").raw();
            let mut text = "模型以未识别的原因停止".to_owned();
            if !raw.is_empty() {
                text.push_str(&format!("（{raw}）"));
            }
            if !content.has_text {
                text.push_str("，未生成正文");
            }
            text
        }
        Some(FinishReasonKind::ToolCalls) => {
            if content.has_text {
                "模型声明工具调用但未返回调用内容".into()
            } else {
                "模型声明工具调用但未返回调用内容，未生成正文".into()
            }
        }
        Some(FinishReasonKind::Stop) | None => {
            if content.has_text {
                return (PublicTurnOutcome::Completed, None);
            }
            if content.has_reasoning {
                "模型仅输出推理内容，未生成正文".into()
            } else if step_ordinal == 0 {
                "模型未返回任何内容".into()
            } else {
                return (PublicTurnOutcome::Completed, None);
            }
        }
    };
    let (outcome, level) = if content.has_text
        && !matches!(
            kind,
            Some(FinishReasonKind::ContentFilter | FinishReasonKind::Refusal)
        ) {
        (PublicTurnOutcome::Completed, NoticeLevel::Warn)
    } else {
        (PublicTurnOutcome::Failed, NoticeLevel::Error)
    };
    (outcome, Some(Notice { level, text }))
}

pub(super) fn outcome_from_progress(
    step_ordinal: u32,
    progress: &StepProgress,
    last_attempt: Option<&AttemptProgress>,
    finish_content: Option<FinishContent>,
    slots: &[InvocationSlot],
) -> Result<(PublicTurnOutcome, Option<Notice>)> {
    let end = resolve_step(progress, slots)?;
    let cause = match &end {
        StepEnd::Finish => {
            let Some(AttemptProgress::Ended {
                end: AttemptEnd::Completed { finish_reason },
                ..
            }) = last_attempt
            else {
                return Err(corrupt(
                    "nodes",
                    "attempts",
                    "已完成步骤缺少 completed 尝试",
                ));
            };
            let content = finish_content
                .ok_or_else(|| corrupt("nodes", "reply", "已完成步骤缺少助手回复"))?;
            return Ok(finish_outcome(
                step_ordinal,
                finish_reason.as_ref(),
                content,
            ));
        }
        StepEnd::Stop { cause } => cause,
        StepEnd::Continue => {
            return Err(corrupt("nodes", "end", "continue 不是轮次结局"));
        }
    };
    let text = match cause {
        StopCause::ProviderError { .. } => last_attempt
            .and_then(|attempt| match attempt {
                AttemptProgress::Sent => None,
                AttemptProgress::Ended { diagnostic, .. } => diagnostic.provider_error.clone(),
            })
            .ok_or_else(|| corrupt("nodes", "diagnostic", "missing final provider diagnostic"))?,
        StopCause::Cancelled => "cancelled by caller".into(),
        StopCause::Deadline => "turn deadline exceeded".into(),
        StopCause::OutputLimit => "model output limit exceeded".into(),
        StopCause::InvalidBatch => "invalid tool call batch".into(),
        StopCause::ProcessExit => "process exited before turn closure".into(),
        StopCause::InvocationIndeterminate { .. } => {
            "tool execution outcome is indeterminate".into()
        }
        StopCause::ModelStepLimit => "model step limit exceeded".into(),
    };
    let (outcome, level) = if *cause == StopCause::Cancelled {
        (PublicTurnOutcome::Cancelled, NoticeLevel::Info)
    } else {
        (PublicTurnOutcome::Failed, NoticeLevel::Error)
    };
    Ok((outcome, Some(Notice { level, text })))
}

pub(super) fn summary(
    step_ordinal: u32,
    progress: &StepProgress,
    attempts: &[AttemptRecord],
    reply: Option<&lattice_conversation::NativeMessage<lattice_conversation::BoundToolCall>>,
    slots: &[InvocationSlot],
) -> Result<TurnSummary> {
    summary_from_progress(
        step_ordinal,
        progress,
        attempts.last().map(|a| &a.progress),
        reply.map(FinishContent::from_message),
        slots,
    )
}

pub(super) fn summary_from_progress(
    step_ordinal: u32,
    progress: &StepProgress,
    last_attempt: Option<&AttemptProgress>,
    finish_content: Option<FinishContent>,
    slots: &[InvocationSlot],
) -> Result<TurnSummary> {
    let (outcome, notice) =
        outcome_from_progress(step_ordinal, progress, last_attempt, finish_content, slots)?;
    Ok(TurnSummary {
        outcome,
        notice,
        progress: progress.clone(),
    })
}

/// 为每个带等待时长的尝试生成一条 Warn 级重试提示。
pub fn retry_notices(attempts: &[AttemptRecord]) -> Result<Vec<RetryNotice>> {
    let mut notices = Vec::new();
    for (index, attempt) in attempts.iter().enumerate() {
        let Some(delay_ms) = attempt.retry_delay_ms else {
            continue;
        };
        let (_, diagnostic) = resolve_attempt(attempt);
        let text = diagnostic
            .provider_error
            .ok_or_else(|| corrupt("nodes", "diagnostic", "missing retry provider diagnostic"))?;
        notices.push(RetryNotice {
            attempt: index as u32,
            delay_ms,
            notice: Notice {
                level: NoticeLevel::Warn,
                text,
            },
        });
    }
    Ok(notices)
}

/// 全空的用量不算报告，这次尝试的费用也随之未知。
pub(super) fn reported_usage(
    usage: Option<lattice_conversation::TokenUsage>,
    cost: Option<lattice_conversation::CostEstimate>,
) -> (
    Option<lattice_conversation::TokenUsage>,
    Option<lattice_conversation::CostEstimate>,
) {
    let usage = usage.and_then(lattice_conversation::TokenUsage::normalized);
    (usage, usage.and(cost))
}

pub(super) fn completed(reply: &CompleteReply) -> AttemptRecord {
    let (usage, cost) = reported_usage(reply.usage, reply.cost);
    AttemptRecord {
        origin: reply.origin.clone(),
        usage,
        usage_kind: reply.usage_kind,
        cost,
        progress: AttemptProgress::Ended {
            end: AttemptEnd::Completed {
                finish_reason: Some(reply.finish_reason.clone()),
            },
            diagnostic: AttemptDiagnostic::default(),
        },
        retry_delay_ms: None,
    }
}
