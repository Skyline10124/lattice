// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 状态消息与退出报告的显示文案；状态消息的等级也只在这里决定。
//! 后端给出等级的消息沿用后端的等级，TUI 自己产生的按消息种类定级。
//! 不调度请求、订阅或退出交接。

use crate::app::Status;
use crate::clipboard::{Backend, ClipboardError};
use lattice_local::{
    CancelStatus, ConnectionStatus, DetachReport, LocalError, ModelAttemptKey, Notice, NoticeLevel,
    PublicTurnOutcome, SubmissionResult, TurnId, TurnSummary,
};

fn status(level: NoticeLevel, text: String) -> Status {
    Status {
        level,
        text,
        closing: None,
        retry: None,
        incomplete: None,
    }
}

fn store_hint(error: &LocalError) -> Option<&'static str> {
    error
        .store
        .as_deref()
        .and_then(lattice_local::store_diagnostic_hint)
}

fn with_store_hint(text: String, error: &LocalError) -> String {
    match store_hint(error) {
        Some(hint) => format!("{text}\n{hint}"),
        None => text,
    }
}

pub(crate) fn model_query_failed_status(message: &str) -> Status {
    status(NoticeLevel::Warn, format!("模型候选查询失败：{message}"))
}

pub(crate) fn model_query_notice(message: &str) -> Status {
    status(NoticeLevel::Info, message.to_owned())
}

pub(crate) fn effort_changed_status(
    before: Option<lattice_local::Effort>,
    after: Option<lattice_local::Effort>,
) -> Status {
    let before = before.map_or_else(|| "未设置".into(), |effort| effort.to_string());
    let after = after.map_or_else(|| "不发送推理参数".into(), |effort| effort.to_string());
    status(
        NoticeLevel::Info,
        format!("换模型后推理档位由 {before} 改为 {after}"),
    )
}

pub(crate) fn configure_failed_status(error: &LocalError) -> Status {
    match error.kind {
        lattice_local::LocalErrorKind::Busy => status(
            NoticeLevel::Warn,
            "当前有一轮正在执行，这一轮执行中不能修改设置".into(),
        ),
        lattice_local::LocalErrorKind::Transport => status(
            NoticeLevel::Warn,
            with_store_hint(format!("修改会话设置结果未知：{}", error.message), error),
        ),
        _ => status(
            NoticeLevel::Error,
            with_store_hint(format!("修改会话设置失败：{}", error.message), error),
        ),
    }
}

fn recovered_notice(turn_id: TurnId) -> String {
    format!("按 TurnId 查到已接受的请求：turn {turn_id}；未重复执行")
}

fn not_accepted_notice(turn_id: TurnId) -> String {
    format!("请求 {turn_id} 未被接受：按 TurnId 查询确认后台没有这个请求")
}

fn not_submitted_notice(turn_id: TurnId) -> String {
    format!("提交在发出前取消：turn {turn_id}；这次提交没有发出")
}

/// 对话记录中的 TurnId 与 statusline 的 session 一样只写前 8 个字符；需要按 TurnId 找回的提示写完整值。
fn short_turn(turn_id: TurnId) -> String {
    turn_id.to_string().chars().take(8).collect()
}

fn cancel_message(status: CancelStatus) -> &'static str {
    match status {
        CancelStatus::Pending => "已请求取消；等待后台接管回执",
        CancelStatus::Taken => "后台已接管取消；持久终态仍待确认",
        CancelStatus::NotTaken => "后台未接管本次取消；不表示没有后台工作，请查询原 Turn",
        CancelStatus::Unknown => "取消确认未知；请按 TurnId 查询或再次明确取消",
        CancelStatus::Moot => "本次取消交接已结束；不作用于其他 Turn，已知结果保持",
    }
}

fn outcome_word(outcome: &PublicTurnOutcome) -> &'static str {
    match outcome {
        PublicTurnOutcome::Completed => "完成",
        PublicTurnOutcome::Failed => "失败",
        PublicTurnOutcome::Cancelled => "已取消",
    }
}

/// 接受结果不明后按 TurnId 查到这一轮已被接受。
pub(crate) fn recovered_status(turn_id: TurnId) -> Status {
    status(NoticeLevel::Info, recovered_notice(turn_id))
}

/// 确定未被接受的提交，原输入留在哪里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeptInput {
    /// 放回了输入区。
    Restored,
    /// 没有放回：输入区已有用户的草稿；原输入仅含文字且在输入历史中。
    History,
    /// 没有放回：输入区已有用户的草稿；原图文中的文字在输入历史中，随附图片未放回。
    HistoryWithoutImages,
    /// 没有放回且没有文字历史：纯图片消息未覆盖新草稿；图片未放回。
    Discarded,
    /// 没有可归还到输入区的内容：本次提交不含输入区内容、已有过确定结果，或不是本客户端在等结果的提交。
    Nothing,
}

fn history_hint(kept: KeptInput) -> &'static str {
    match kept {
        KeptInput::Restored | KeptInput::Nothing => "",
        KeptInput::History => "；原输入未放回，可按 Ctrl+↑ 从输入历史找回",
        KeptInput::HistoryWithoutImages => {
            "；原文字未放回，可按 Ctrl+↑ 从输入历史找回，随附图片未放回"
        }
        KeptInput::Discarded => "；图片未放回",
    }
}

/// 实时回执与找回时输入随即归还；退出报告与旧句柄的交接不归还，文案不写输入的去向。
/// 没有可归还的输入时同样不写，只说这次请求未被接受。
pub(crate) fn not_accepted_status(turn_id: TurnId, kept: KeptInput) -> Status {
    let notice = not_accepted_notice(turn_id);
    let kept = match kept {
        KeptInput::Restored => "，输入已保留",
        KeptInput::History
        | KeptInput::HistoryWithoutImages
        | KeptInput::Discarded
        | KeptInput::Nothing => history_hint(kept),
    };
    status(NoticeLevel::Error, format!("{notice}{kept}"))
}

/// 粘贴本机图片文件失败，不插入任何内容。
pub(crate) fn paste_image_failed_status(error: &LocalError) -> Status {
    status(
        NoticeLevel::Error,
        format!("无法粘贴图片：{}", error.message),
    )
}

pub(crate) fn clipboard_failed_status(error: &ClipboardError) -> Status {
    match error {
        ClipboardError::NoSession => status(
            NoticeLevel::Warn,
            "未检测到图形会话（WAYLAND_DISPLAY 或 DISPLAY），无法读取剪贴板；可直接粘贴本地图片路径"
                .into(),
        ),
        ClipboardError::Missing(Backend::Wayland) => status(
            NoticeLevel::Warn,
            "未找到 wl-paste，请安装 wl-clipboard，或直接粘贴本地图片路径".into(),
        ),
        ClipboardError::Missing(Backend::X11) => status(
            NoticeLevel::Warn,
            "未找到 xclip，请安装 xclip，或直接粘贴本地图片路径".into(),
        ),
        ClipboardError::TooLarge => status(
            NoticeLevel::Error,
            "剪贴板内容超过 3,932,160 字节（3.75 MiB），未插入".into(),
        ),
        ClipboardError::Failed(detail) => {
            status(NoticeLevel::Warn, format!("无法读取剪贴板：{detail}"))
        }
    }
}

pub(crate) fn clipboard_stage_failed_status(error: &anyhow::Error) -> Status {
    status(NoticeLevel::Error, format!("无法暂存剪贴板图片：{error}"))
}

/// 提交前本地预检未通过，请求尚未发出。
pub(crate) fn preflight_failed_status(error: &LocalError) -> Status {
    status(
        NoticeLevel::Error,
        format!("无法提交：{}；输入已保留", error.message),
    )
}

pub(crate) fn rejected_status(turn_id: TurnId, error: &LocalError, kept: KeptInput) -> Status {
    let text = if error.conflict == Some(lattice_local::ConflictReason::SettingsChanged) {
        format!(
            "请求 {} 被拒绝：会话设置已变更，请确认当前设置后重试{}",
            turn_id,
            history_hint(kept)
        )
    } else if error.conflict == Some(lattice_local::ConflictReason::PositionChanged) {
        format!(
            "请求 {} 被拒绝：会话位置已变更，请确认当前历史后重试{}",
            turn_id,
            history_hint(kept)
        )
    } else {
        format!(
            "请求 {} 被拒绝或回执失败：{}{}",
            turn_id,
            error.message,
            history_hint(kept)
        )
    };
    status(NoticeLevel::Error, with_store_hint(text, error))
}

pub(crate) fn submission_unknown_status(turn_id: TurnId, error: Option<&LocalError>) -> Status {
    let mut text = format!("提交结果未知：{turn_id}；继续观察同一请求，不自动重发");
    if let Some(error) = error {
        text.push('\n');
        text.push_str(&error.message);
        text = with_store_hint(text, error);
    }
    status(NoticeLevel::Warn, text)
}

pub(crate) fn not_submitted_status(turn_id: TurnId, kept: KeptInput) -> Status {
    let notice = not_submitted_notice(turn_id);
    status(NoticeLevel::Info, format!("{notice}{}", history_hint(kept)))
}

/// 取消状态与它的诊断是同一件事：合成一条消息，带诊断时按 Error。
pub(crate) fn cancellation_status(
    turn_id: TurnId,
    cancel: CancelStatus,
    error: Option<&LocalError>,
) -> Status {
    let mut text = format!("{}：{}", cancel_message(cancel), turn_id);
    let level = match (error, cancel) {
        (Some(error), _) => {
            text.push_str("\n取消诊断：");
            text.push_str(&error.message);
            text = with_store_hint(text, error);
            NoticeLevel::Error
        }
        (None, CancelStatus::NotTaken | CancelStatus::Unknown) => NoticeLevel::Warn,
        (None, CancelStatus::Pending | CancelStatus::Taken | CancelStatus::Moot) => {
            NoticeLevel::Info
        }
    };
    status(level, text)
}

pub(crate) fn older_turns_unavailable_status(error: &LocalError) -> Status {
    status(
        NoticeLevel::Warn,
        with_store_hint(
            format!(
                "更早的轮读取失败；再次翻到顶部时重新读取：{}",
                error.message
            ),
            error,
        ),
    )
}

pub(crate) fn observation_lost_status(cause: &ConnectionStatus) -> Status {
    match cause {
        ConnectionStatus::Eof => status(
            NoticeLevel::Warn,
            "观察连接结束；不代表 Turn 已关闭，/reconnect 重连".into(),
        ),
        ConnectionStatus::Idle => status(
            NoticeLevel::Warn,
            format!(
                "观察 {} s 无增量；执行状态未知，/reconnect 重连",
                lattice_local::STREAM_IDLE_TIMEOUT_SECS
            ),
        ),
        ConnectionStatus::Error(error)
            if error.kind == lattice_local::LocalErrorKind::IncompatibleBackend =>
        {
            status(
                NoticeLevel::Error,
                with_store_hint(
                    format!(
                        "本地协议版本不兼容，请退出并重启匹配的前端：{}",
                        error.message
                    ),
                    error,
                ),
            )
        }
        ConnectionStatus::Error(error) => status(
            NoticeLevel::Warn,
            with_store_hint(
                format!(
                    "观察连接出错；执行状态未知，/reconnect 重连：{}",
                    error.message
                ),
                error,
            ),
        ),
    }
}

/// 会话头中后台已知的这一轮执行诊断。
pub(crate) fn execution_diagnostic_status(error: &LocalError) -> Status {
    status(
        NoticeLevel::Error,
        with_store_hint(format!("执行诊断：{}", error.message), error),
    )
}

pub(crate) fn orphaned_turn_status(turn_id: TurnId) -> Status {
    status(
        NoticeLevel::Warn,
        format!(
            "turn {} 的执行者已经消失，它停在已写入的进度；可以直接发送新消息或退回",
            short_turn(turn_id)
        ),
    )
}

/// 旧句柄退出报告中的一行；只作历史说明，不代表当前目标的状态。
pub(crate) fn handoff_status(line: &str) -> Status {
    status(NoticeLevel::Info, format!("历史交接：{line}"))
}

/// 停止尝试的正文保留在对话记录内，说明按尝试归属随条目原位更新。
pub(crate) fn incomplete_attempt_status(key: ModelAttemptKey) -> Status {
    Status {
        level: NoticeLevel::Info,
        text: format!(
            "第 {} 次请求已中断，回复不完整",
            key.attempt_ordinal.saturating_add(1)
        ),
        closing: None,
        retry: None,
        incomplete: Some(key),
    }
}

/// 重试提示沿用 Step 条目中该提示的等级。
/// `key` 是失败的那次尝试，`attempt_ordinal` 从 0 起。
pub(crate) fn retry_status(key: ModelAttemptKey, delay_ms: u64, notice: Notice) -> Status {
    Status {
        level: notice.level,
        text: format!(
            "第 {} 次请求失败，{} ms 后重试：{}",
            key.attempt_ordinal.saturating_add(1),
            delay_ms,
            notice.text
        ),
        closing: None,
        retry: Some(key),
        incomplete: None,
    }
}

/// Turn 结局沿用 notice 的等级（含带 Warn 的 Completed）；没有 notice 时按 Info。结局符号由渲染层添加。
pub(crate) fn closing_status(turn_id: TurnId, summary: TurnSummary) -> Status {
    let word = outcome_word(&summary.outcome);
    let (level, text) = match summary.notice {
        Some(notice) => (
            notice.level,
            format!("turn {} {}：{}", short_turn(turn_id), word, notice.text),
        ),
        None => (
            NoticeLevel::Info,
            format!("turn {} {word}", short_turn(turn_id)),
        ),
    };
    Status {
        level,
        text,
        closing: Some((turn_id, summary.outcome)),
        retry: None,
        incomplete: None,
    }
}

/// app 按已确认的会话头与条目对退出报告所述那一轮已知的情况。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Viewed {
    /// 结局已显示在对话记录中，不再重述。
    ClosingShown,
    /// 这一轮已经结束：最后一步已关闭，或者会话头说明它不在执行（当前位置在别处，或没有 Owner）。
    Ended,
    /// 没有更多已知情况。
    Unknown,
}

/// 仅格式化共同句柄交付的退出报告；五秒交接及其判定全部属于 LocalTurn。
pub(crate) fn detach_lines(report: DetachReport, viewed: Viewed) -> Vec<String> {
    let mut lines = Vec::new();
    let identity = format!(
        "session {} turn {}",
        report.session_id,
        report
            .turn_id
            .map_or_else(|| "未知".into(), |id| id.to_string())
    );
    if let Some(receipt) = &report.submission {
        lines.push(match &receipt.result {
            SubmissionResult::Accepted { .. } if receipt.recovered => {
                let notice = recovered_notice(receipt.turn_id);
                format!("请求 {identity}：{notice}")
            }
            SubmissionResult::Accepted { .. } => format!("请求 {identity}：已确认接受"),
            SubmissionResult::Rejected { error } => {
                let message = &error.message;
                format!("请求 {identity} 被拒绝或回执失败：{message}")
            }
            // 与实时回执一样按来源区分：不来自查询的是发出前取消。
            SubmissionResult::NotAccepted if receipt.recovered => {
                not_accepted_notice(receipt.turn_id)
            }
            SubmissionResult::NotAccepted => not_submitted_notice(receipt.turn_id),
            SubmissionResult::Unknown { error } => {
                let detail = error
                    .as_ref()
                    .map_or_else(String::new, |error| format!("：{}", error.message));
                format!("提交结果未知：{identity}；请按原身份查询{detail}")
            }
        });
        let error = match &receipt.result {
            SubmissionResult::Rejected { error }
            | SubmissionResult::Unknown { error: Some(error) } => Some(error),
            _ => None,
        };
        if let Some(hint) = error.and_then(store_hint) {
            lines.push(hint.to_owned());
        }
    }
    if let Some(status) = report.cancel {
        match status {
            CancelStatus::Taken | CancelStatus::Moot => {
                let message = cancel_message(status);
                lines.push(format!("{message}：{identity}"))
            }
            CancelStatus::Pending | CancelStatus::Unknown | CancelStatus::NotTaken => {
                let message = cancel_message(status);
                lines.push(format!(
                    "取消未确认：{identity}；{message}；后台可能仍接受或执行，请按原身份查询"
                ))
            }
        }
    }
    if let Some(error) = report.cancel_error {
        let message = &error.message;
        lines.push(format!("取消诊断：{identity}：{message}"));
        if let Some(hint) = store_hint(&error) {
            lines.push(hint.to_owned());
        }
    }
    if let Some(error) = report.submission_diagnostic {
        let message = &error.message;
        lines.push(format!(
            "提交结果未知：{identity}；{message}；已知观察与完成结果保持"
        ));
        if let Some(hint) = store_hint(&error) {
            lines.push(hint.to_owned());
        }
    }
    // 未关闭时 summary 只说明执行者此刻消失会得到什么，不是结局。是否已结束只采用 app 按已确认的
    // 会话头与条目作出的判定：报告中的会话头可能早于这一轮被接受，也可能还没等到同一次推送里的
    // 当前位置条目。
    let ended = viewed == Viewed::Ended
        || report
            .summary
            .as_ref()
            .is_some_and(|summary| summary.progress.is_closed());
    if ended
        && viewed != Viewed::ClosingShown
        && let (Some(turn_id), Some(summary)) = (report.turn_id, &report.summary)
    {
        let word = outcome_word(&summary.outcome);
        lines.push(match &summary.notice {
            Some(notice) => {
                let text = &notice.text;
                format!("Turn {turn_id} {word}：{text}")
            }
            None => format!("Turn {turn_id} {word}"),
        });
    }
    lines
}
