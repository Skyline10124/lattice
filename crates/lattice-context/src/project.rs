// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 有效模型上下文到 provider 中立历史序列的确定性投影 `EffectiveContext::project()`（ADR 0014 第 4 节），
//! 以及按首步与工具续步两个入口产出带类型请求历史的 `project_first_step()` 与 `project_continuation()`。

use lattice_conversation::{
    BoundToolCall, ConversationItem, MessagePart, MessageRole, MessageSemantic, NativeMessage,
    RequestHistory, RequestHistoryError, StepContent, StopCause,
};

use crate::channel::Channel;
use crate::resolve::{EffectiveContext, EntryData, InputState, PathEntry, StepState};
use crate::types::TimeZoneSource;

const CLOSE_TAG: &str = "</lattice-context>";

/// 判断单条路径归约条目在投影阶段是否会产出非空的 [`ConversationItem`]。
/// 与 [`EffectiveContext::project`] 共享唯一判定规则，供增量游标以 O(1) 维护投影计数。
pub(crate) fn entry_is_projected(entry: &PathEntry) -> bool {
    match &entry.data {
        EntryData::Input { state, .. } => {
            matches!(state, InputState::Active { parts } if !parts.is_empty())
        }
        EntryData::Step { state } => match state {
            StepState::Active { content, .. } | StepState::Replaced(content) => {
                !content.assistant.parts.is_empty() || !content.results.is_empty()
            }
            StepState::Partial { .. } => true,
            StepState::Omitted => false,
        },
    }
}

impl EffectiveContext {
    /// 投影为首步请求历史，有效上下文必须以用户输入消息结尾。
    pub fn project_first_step(&self) -> Result<RequestHistory, RequestHistoryError> {
        RequestHistory::first_step(self.project())
    }

    /// 投影为工具续步请求历史，有效上下文必须以调用非空且结果全部确定的已完成工具步骤结尾。
    pub fn project_continuation(&self) -> Result<RequestHistory, RequestHistoryError> {
        RequestHistory::continuation(self.project())
    }

    /// 将有效模型上下文投影为 provider 中立的对话历史序列（不拼接 `system_prompt`）。
    pub fn project(&self) -> Vec<ConversationItem> {
        let mut items = Vec::with_capacity(self.state.entries.len());

        for entry in &self.state.entries {
            if !entry_is_projected(entry) {
                continue;
            }
            match &entry.data {
                EntryData::Input {
                    channel,
                    accepted_at,
                    timezone,
                    state: InputState::Active { parts },
                } => {
                    items.push(ConversationItem::Message(project_input(
                        channel,
                        accepted_at,
                        timezone.as_ref(),
                        parts,
                    )));
                }
                EntryData::Step {
                    state: StepState::Active { content, .. } | StepState::Replaced(content),
                } => {
                    items.push(ConversationItem::Step(content.clone()));
                }
                EntryData::Step {
                    state: StepState::Partial { text, cause },
                } => {
                    items.push(ConversationItem::Step(project_partial_step(text, cause)));
                }
                EntryData::Input {
                    state: InputState::Omitted,
                    ..
                }
                | EntryData::Step {
                    state: StepState::Omitted,
                } => {
                    unreachable!("entry_is_projected 已过滤已移出或空内容条目")
                }
            }
        }

        items
    }
}

fn project_input(
    channel: &Channel,
    accepted_at: &str,
    timezone: Option<&(String, TimeZoneSource)>,
    parts: &[MessagePart<BoundToolCall>],
) -> NativeMessage<BoundToolCall> {
    let open = match timezone {
        Some((name, source)) => format!(
            "<lattice-context channel=\"{}\" accepted_at=\"{}\" timezone=\"{}\" timezone_source=\"{}\">",
            escape_attr(channel.as_str()),
            escape_attr(accepted_at),
            escape_attr(name),
            source.as_str(),
        ),
        None => format!(
            "<lattice-context channel=\"{}\" accepted_at=\"{}\">",
            escape_attr(channel.as_str()),
            escape_attr(accepted_at),
        ),
    };

    if parts.len() == 1 {
        let wrapped = match &parts[0].semantic {
            MessageSemantic::Text { text } => vec![text_part(format!(
                "{open}\n{}\n{CLOSE_TAG}",
                escape_body_text(text)
            ))],
            MessageSemantic::Image { image } => vec![
                text_part(open),
                MessagePart::semantic_only(MessageSemantic::Image { image: *image }),
                text_part(CLOSE_TAG.to_owned()),
            ],
            MessageSemantic::Reasoning { .. } | MessageSemantic::ToolCall { .. } => {
                unreachable!("ContextInput 仅包含 Text 与 Image 片段")
            }
        };
        return NativeMessage::new(MessageRole::User, None, wrapped);
    }

    let last_index = parts.len() - 1;
    let mut wrapped = Vec::with_capacity(parts.len() + 2);
    for (index, part) in parts.iter().enumerate() {
        let is_first = index == 0;
        let is_last = index == last_index;
        match &part.semantic {
            MessageSemantic::Text { text } => {
                let escaped = escape_body_text(text);
                if is_first {
                    wrapped.push(text_part(format!("{open}\n{escaped}")));
                } else if is_last {
                    wrapped.push(text_part(format!("{escaped}\n{CLOSE_TAG}")));
                } else {
                    wrapped.push(text_part(escaped));
                }
            }
            MessageSemantic::Image { image } => {
                if is_first {
                    wrapped.push(text_part(open.clone()));
                }
                wrapped.push(MessagePart::semantic_only(MessageSemantic::Image {
                    image: *image,
                }));
                if is_last {
                    wrapped.push(text_part(CLOSE_TAG.to_owned()));
                }
            }
            MessageSemantic::Reasoning { .. } | MessageSemantic::ToolCall { .. } => {
                unreachable!("ContextInput 仅包含 Text 与 Image 片段")
            }
        }
    }

    NativeMessage::new(MessageRole::User, None, wrapped)
}

fn text_part(text: String) -> MessagePart<BoundToolCall> {
    MessagePart::semantic_only(MessageSemantic::Text { text })
}

fn escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_body_text(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let content = line.strip_suffix('\r').unwrap_or(line);
            if content.trim_start_matches('\\') == CLOSE_TAG {
                format!("\\{line}")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn project_partial_step(text: &str, cause: &StopCause) -> StepContent {
    let (cause_code, reason_zh) = match cause {
        StopCause::ProviderError { .. } => (
            "provider_error",
            "本条助手回复因模型服务流式响应中断而未完成，未完成的工具调用未执行。",
        ),
        StopCause::Cancelled => (
            "cancelled",
            "本条助手回复因用户取消而未完成，未完成的工具调用未执行。",
        ),
        StopCause::Deadline => (
            "deadline",
            "本条助手回复因达到本轮执行时限（deadline）而未完成，未完成的工具调用未执行。",
        ),
        StopCause::OutputLimit => (
            "output_limit",
            "本条助手回复因超出单次输出字节上限而被截断，未完成的工具调用未执行。",
        ),
        StopCause::InvalidBatch => (
            "invalid_batch",
            "本条助手回复因工具调用批次校验失败而被拒绝，仅保留已输出正文，工具调用未执行。",
        ),
        StopCause::ProcessExit => (
            "process_exit",
            "本条助手回复因后台进程退出而未完成，未完成的工具调用未执行。",
        ),
        StopCause::InvocationIndeterminate { .. } | StopCause::ModelStepLimit => {
            unreachable!("停止步骤入口已拒绝步骤级原因")
        }
    };
    let escaped_partial_text = text
        .split('\n')
        .map(|line| {
            let content = line.strip_suffix('\r').unwrap_or(line);
            let trimmed = content.trim_start_matches('\\');
            if trimmed == "</lattice-interrupted>" || trimmed.starts_with("<lattice-interrupted") {
                format!("\\{line}")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let projected = format!(
        "{escaped_partial_text}\n<lattice-interrupted cause=\"{cause_code}\">{reason_zh}</lattice-interrupted>"
    );
    StepContent {
        assistant: NativeMessage::new(MessageRole::Assistant, None, vec![text_part(projected)]),
        results: Vec::new(),
    }
}
