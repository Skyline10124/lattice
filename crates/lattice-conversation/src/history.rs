// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Provider-neutral 的结构化对话历史项与模型请求历史，不拥有持久化、锁或 I/O。

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::message::NativeMessage;
use crate::tool_call::BoundToolCall;
use crate::{
    InvocationId, MAX_TOOL_CALLS_PER_BATCH, MessageRole, MessageSemantic, ResultPayload,
    StepContent, StepPairingError, ToolResultOutcome, validate_step_pairing,
};

/// 生产历史只含用户消息及完整配对的 Step，系统提示不进入历史，也不承接旧 Tool 字符串。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "content",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationItem {
    Message(NativeMessage<BoundToolCall>),
    Step(crate::StepContent),
}

/// 请求历史条目的只读借用视图。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConversationItemRef<'a> {
    Message(&'a NativeMessage<BoundToolCall>),
    Step(&'a StepContent),
}

/// 可作为首步请求结尾的用户消息，只含无回放状态的文本与图片。
#[derive(Clone, Debug, PartialEq)]
pub struct UserMessage(NativeMessage<BoundToolCall>);

impl UserMessage {
    /// 核验用户消息形状，保留原始片段顺序与空文本。
    pub fn new(message: NativeMessage<BoundToolCall>) -> Result<Self, RequestHistoryError> {
        if message.role != MessageRole::User {
            return Err(RequestHistoryError::UnexpectedUserRole {
                actual: message.role,
            });
        }
        if message.provider_origin.is_some() {
            return Err(RequestHistoryError::UserHasProviderOrigin);
        }
        if message.parts.is_empty() {
            return Err(RequestHistoryError::EmptyUserParts);
        }
        for (index, part) in message.parts.iter().enumerate() {
            if !matches!(
                part.semantic,
                MessageSemantic::Text { .. } | MessageSemantic::Image { .. }
            ) {
                return Err(RequestHistoryError::UnsupportedUserPart { part: index + 1 });
            }
            if part.replay_state.is_some() {
                return Err(RequestHistoryError::UserPartHasReplayState { part: index + 1 });
            }
        }
        Ok(Self(message))
    }

    pub fn as_message(&self) -> &NativeMessage<BoundToolCall> {
        &self.0
    }
}

/// 调用非空、配对完整且每个调用都返回成功或失败的工具步骤。
#[derive(Clone, Debug, PartialEq)]
pub struct CompletedToolStep(StepContent);

impl CompletedToolStep {
    /// 核验配对、调用数量与结果，确保该步骤可作为工具续步请求的结尾。
    pub fn new(step: StepContent) -> Result<Self, RequestHistoryError> {
        validate_step_pairing(&step)?;
        let actual = step.results.len();
        if !(1..=MAX_TOOL_CALLS_PER_BATCH).contains(&actual) {
            return Err(RequestHistoryError::ToolCallCountOutOfRange { actual });
        }
        for result in &step.results {
            match &result.payload {
                ResultPayload::Succeeded(_) | ResultPayload::Failed(_) => {}
                ResultPayload::Cancelled
                | ResultPayload::Deadline
                | ResultPayload::NotExecuted
                | ResultPayload::Indeterminate(_) => {
                    return Err(RequestHistoryError::NonDeterministicToolResult {
                        invocation: result.invocation_id,
                        outcome: result.payload.outcome(),
                    });
                }
            }
        }
        Ok(Self(step))
    }

    pub fn as_step(&self) -> &StepContent {
        &self.0
    }
}

/// 模型请求的两种合法结尾。
#[derive(Clone, Debug, PartialEq)]
pub enum RequestTail {
    User(UserMessage),
    ToolResults(CompletedToolStep),
}

/// 已核验结尾的模型请求历史；前缀内容与顺序保持原样。
#[derive(Clone, Debug, PartialEq)]
pub struct RequestHistory {
    prefix: Vec<ConversationItem>,
    tail: RequestTail,
}

impl RequestHistory {
    /// 构造新一轮首步历史，末项必须为合法用户消息，不核验前缀。
    pub fn first_step(mut items: Vec<ConversationItem>) -> Result<Self, RequestHistoryError> {
        let last = items.pop().ok_or(RequestHistoryError::Empty)?;
        let tail = match last {
            ConversationItem::Message(message) => RequestTail::User(UserMessage::new(message)?),
            ConversationItem::Step(_) => return Err(RequestHistoryError::FirstStepEndsWithStep),
        };
        Ok(Self {
            prefix: items,
            tail,
        })
    }

    /// 构造同一轮工具续步历史，末项必须为已完成工具步骤，不核验前缀。
    pub fn continuation(mut items: Vec<ConversationItem>) -> Result<Self, RequestHistoryError> {
        let last = items.pop().ok_or(RequestHistoryError::Empty)?;
        let tail = match last {
            ConversationItem::Step(step) => RequestTail::ToolResults(CompletedToolStep::new(step)?),
            ConversationItem::Message(_) => {
                return Err(RequestHistoryError::ContinuationEndsWithMessage);
            }
        };
        Ok(Self {
            prefix: items,
            tail,
        })
    }

    /// 按对话顺序借用遍历前缀与末项，支持 `.rev()`。
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = ConversationItemRef<'_>> + '_ {
        let prefix = self.prefix.iter().map(|item| match item {
            ConversationItem::Message(message) => ConversationItemRef::Message(message),
            ConversationItem::Step(step) => ConversationItemRef::Step(step),
        });
        let tail = match &self.tail {
            RequestTail::User(user) => ConversationItemRef::Message(user.as_message()),
            RequestTail::ToolResults(step) => ConversationItemRef::Step(step.as_step()),
        };
        prefix.chain(std::iter::once(tail))
    }

    pub fn prefix(&self) -> &[ConversationItem] {
        &self.prefix
    }

    pub fn tail(&self) -> &RequestTail {
        &self.tail
    }
}

/// 模型请求历史不满足指定入口的结尾要求。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum RequestHistoryError {
    #[error("模型请求历史不能为空")]
    Empty,
    #[error("首步模型请求必须以用户消息结尾，当前末尾为步骤")]
    FirstStepEndsWithStep,
    #[error("工具续步模型请求必须以已完成工具步骤结尾，当前末尾为消息")]
    ContinuationEndsWithMessage,
    #[error("用户消息角色必须为 user")]
    UnexpectedUserRole { actual: MessageRole },
    #[error("用户消息不能携带 provider_origin")]
    UserHasProviderOrigin,
    #[error("用户消息片段不能为空")]
    EmptyUserParts,
    #[error("第 {part} 个用户消息片段无效，仅允许文本和图片")]
    UnsupportedUserPart {
        /// 从 1 开始的片段序号。
        part: usize,
    },
    #[error("第 {part} 个用户消息片段不能携带回放状态")]
    UserPartHasReplayState {
        /// 从 1 开始的片段序号。
        part: usize,
    },
    #[error(transparent)]
    StepPairing(#[from] StepPairingError),
    #[error("工具调用数量须在 1 到 {MAX_TOOL_CALLS_PER_BATCH} 之间，当前为 {actual}")]
    ToolCallCountOutOfRange { actual: usize },
    #[error(
        "工具续步仅允许 Succeeded 或 Failed，调用 InvocationId({invocation}) 的结果为 {}",
        .outcome.as_str()
    )]
    NonDeterministicToolResult {
        invocation: InvocationId,
        outcome: ToolResultOutcome,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ImageMediaType, ImageRef, IndeterminateCause, MAX_TOOL_CONTENT_BYTES, MessagePart,
        ModelMessageAddress, OpaqueProviderState, Protocol, ProviderId, ReplayOrigin, SessionId,
        StoredToolResult, SuccessContent, ToolCallAddress, ToolError, TurnId, UnboundToolCall,
        tool_content_digest,
    };
    use serde_json::json;

    fn text_part(text: &str) -> MessagePart<BoundToolCall> {
        MessagePart::semantic_only(MessageSemantic::Text { text: text.into() })
    }

    fn user_message(text: &str) -> NativeMessage<BoundToolCall> {
        NativeMessage::new(MessageRole::User, None, vec![text_part(text)])
    }

    fn text_step(text: &str) -> StepContent {
        StepContent {
            assistant: NativeMessage::new(MessageRole::Assistant, None, vec![text_part(text)]),
            results: vec![],
        }
    }

    fn tool_step(count: usize) -> StepContent {
        tool_step_from(0, count)
    }

    /// 调用身份从 `first` 起编号，使同一份历史里的多个步骤互不重复。
    fn tool_step_from(first: usize, count: usize) -> StepContent {
        let mut step = StepContent {
            assistant: NativeMessage::new(MessageRole::Assistant, None, vec![]),
            results: vec![],
        };
        for index in 0..count {
            let invocation_id =
                InvocationId::parse(&format!("00000000-0000-4000-8000-{:012x}", first + index))
                    .expect("调用身份应合法");
            let call = UnboundToolCall {
                provider_call_id: Some(format!("call_{index}")),
                name: "read_file".into(),
                arguments: json!({"path": index.to_string()}),
            }
            .bind(
                invocation_id,
                ToolCallAddress {
                    message: ModelMessageAddress {
                        session_id: SessionId::parse("3f8b2c1a7d4e4f5a8b9c0d1e2f3a4b5c")
                            .expect("会话身份应合法"),
                        turn_id: TurnId::parse("3f8b2c1a-7d4e-4f5a-8b9c-0d1e2f3a4b5c")
                            .expect("轮次身份应合法"),
                        model_step_ordinal: 0,
                    },
                    part_ordinal: index as u32,
                },
            );
            step.assistant
                .parts
                .push(MessagePart::semantic_only(MessageSemantic::ToolCall {
                    call,
                }));
            let payload = match index % 3 {
                0 => ResultPayload::Succeeded(SuccessContent::Json {
                    value: json!("正文"),
                    digest: tool_content_digest("\"正文\""),
                    byte_length: 8,
                }),
                1 => ResultPayload::Succeeded(SuccessContent::OutputTooLarge {
                    digest: [2; 32],
                    byte_length: (MAX_TOOL_CONTENT_BYTES + 1) as u64,
                }),
                _ => ResultPayload::Failed(ToolError {
                    code: "not_found".into(),
                    message: "文件不存在".into(),
                }),
            };
            step.results.push(StoredToolResult {
                subcalls: vec![],
                invocation_id,
                name: "read_file".into(),
                payload,
            });
        }
        step
    }

    #[test]
    fn user_message_validates_role_origin_parts_and_replay_state() {
        let image = MessagePart::semantic_only(MessageSemantic::Image {
            image: ImageRef {
                sha256: [1; 32],
                media_type: ImageMediaType::Png,
                byte_length: 64,
            },
        });
        let interleaved = NativeMessage::new(
            MessageRole::User,
            None,
            vec![
                text_part("图前"),
                image.clone(),
                text_part(""),
                text_part("图后"),
            ],
        );
        let mut wrong_role = user_message("正文");
        wrong_role.role = MessageRole::Assistant;
        let mut with_origin = user_message("正文");
        with_origin.provider_origin = Some(ReplayOrigin {
            protocol: Protocol::Messages,
            provider_id: ProviderId::parse("test").expect("来源标识应合法"),
        });
        let mut reasoning = user_message("正文");
        reasoning
            .parts
            .push(MessagePart::semantic_only(MessageSemantic::Reasoning {
                text: "推理".into(),
            }));
        let mut call = user_message("正文");
        call.parts.extend(tool_step(1).assistant.parts);
        let mut text_replay = user_message("正文");
        text_replay.parts.push(text_part(""));
        text_replay.parts[1].replay_state =
            Some(OpaqueProviderState::new("签名").expect("回放状态应合法"));
        let mut image_replay = user_message("正文");
        image_replay.parts.push(image);
        image_replay.parts[1].replay_state =
            Some(OpaqueProviderState::new("签名").expect("回放状态应合法"));

        for (label, message, error) in [
            ("图文交错并保留空文本", interleaved, None),
            ("仅有空文本", user_message(""), None),
            (
                "用户角色错误",
                wrong_role,
                Some(RequestHistoryError::UnexpectedUserRole {
                    actual: MessageRole::Assistant,
                }),
            ),
            (
                "用户带来源",
                with_origin,
                Some(RequestHistoryError::UserHasProviderOrigin),
            ),
            (
                "片段为空",
                NativeMessage::new(MessageRole::User, None, vec![]),
                Some(RequestHistoryError::EmptyUserParts),
            ),
            (
                "包含推理片段",
                reasoning,
                Some(RequestHistoryError::UnsupportedUserPart { part: 2 }),
            ),
            (
                "包含调用片段",
                call,
                Some(RequestHistoryError::UnsupportedUserPart { part: 2 }),
            ),
            (
                "文本带回放状态",
                text_replay,
                Some(RequestHistoryError::UserPartHasReplayState { part: 2 }),
            ),
            (
                "图片带回放状态",
                image_replay,
                Some(RequestHistoryError::UserPartHasReplayState { part: 2 }),
            ),
        ] {
            let actual = UserMessage::new(message.clone());
            match error {
                Some(error) => assert_eq!(actual, Err(error), "{label}"),
                None => assert_eq!(
                    actual.expect("合法用户消息应通过").as_message(),
                    &message,
                    "{label}"
                ),
            }
        }
    }

    #[test]
    fn completed_tool_step_requires_bounded_paired_deterministic_results() {
        let mut mismatched = tool_step(1);
        mismatched.results.clear();
        let mut cases = vec![
            ("单个调用", tool_step(1), None),
            (
                "调用数达到上限且结果混合",
                tool_step(MAX_TOOL_CALLS_PER_BATCH),
                None,
            ),
            (
                "没有调用",
                text_step("完成正文"),
                Some(RequestHistoryError::ToolCallCountOutOfRange { actual: 0 }),
            ),
            (
                "调用数超过上限",
                tool_step(33),
                Some(RequestHistoryError::ToolCallCountOutOfRange { actual: 33 }),
            ),
            (
                "配对校验错误透传",
                mismatched,
                Some(RequestHistoryError::StepPairing(
                    StepPairingError::ResultCountMismatch {
                        calls: 1,
                        results: 0,
                    },
                )),
            ),
        ];
        for (label, payload, outcome) in [
            (
                "已取消",
                ResultPayload::Cancelled,
                ToolResultOutcome::Cancelled,
            ),
            (
                "已超时",
                ResultPayload::Deadline,
                ToolResultOutcome::Deadline,
            ),
            (
                "调用未执行",
                ResultPayload::NotExecuted,
                ToolResultOutcome::NotExecuted,
            ),
            (
                "没有取得结果",
                ResultPayload::Indeterminate(IndeterminateCause::NoResult),
                ToolResultOutcome::Indeterminate,
            ),
        ] {
            let mut step = tool_step(2);
            step.results[1].payload = payload;
            cases.push((
                label,
                step,
                Some(RequestHistoryError::NonDeterministicToolResult {
                    invocation: InvocationId::parse("00000000-0000-4000-8000-000000000001")
                        .expect("调用身份应合法"),
                    outcome,
                }),
            ));
        }
        for (label, step, error) in cases {
            let actual = CompletedToolStep::new(step.clone());
            match error {
                Some(error) => assert_eq!(actual, Err(error), "{label}"),
                None => assert_eq!(
                    actual.expect("已完成工具步骤应通过").as_step(),
                    &step,
                    "{label}"
                ),
            }
        }
    }

    #[test]
    fn request_history_iter_preserves_order_and_supports_reverse() {
        let user = user_message("较早的输入");
        let step = text_step("较早的回复");
        let next_user = user_message("新的输入");
        let next_step = tool_step(1);
        let prefix = vec![
            ConversationItem::Message(user.clone()),
            ConversationItem::Step(step.clone()),
        ];
        let mut first = prefix.clone();
        first.push(ConversationItem::Message(next_user.clone()));
        let mut continuation = prefix;
        continuation.push(ConversationItem::Step(next_step.clone()));
        for (history, tail) in [
            (
                RequestHistory::first_step(first).expect("首步历史应合法"),
                ConversationItemRef::Message(&next_user),
            ),
            (
                RequestHistory::continuation(continuation).expect("续步历史应合法"),
                ConversationItemRef::Step(&next_step),
            ),
        ] {
            assert_eq!(
                history.iter().collect::<Vec<_>>(),
                vec![
                    ConversationItemRef::Message(&user),
                    ConversationItemRef::Step(&step),
                    tail,
                ],
                "正向遍历应先给出前缀，再给出末项"
            );
            assert_eq!(
                history.iter().rev().collect::<Vec<_>>(),
                vec![
                    tail,
                    ConversationItemRef::Step(&step),
                    ConversationItemRef::Message(&user),
                ],
                "反向遍历应先给出末项，再逆序给出前缀"
            );
        }
    }

    #[test]
    fn request_history_keeps_prefix_and_validates_explicit_tail_kind() {
        // 前缀取真实历史的形态：更早的输入、正常结束的纯文本步骤，以及停止后留有未执行调用的步骤；
        // 两个入口只核验末项，前缀内容与顺序原样保留。
        let mut stopped = tool_step_from(10, 2);
        stopped.results[1].payload = ResultPayload::NotExecuted;
        let prefix = vec![
            ConversationItem::Message(user_message("更早的输入")),
            ConversationItem::Step(text_step("历史正文")),
            ConversationItem::Message(user_message("停止前的输入")),
            ConversationItem::Step(stopped),
        ];
        let user = user_message("新一轮");
        let step = tool_step(1);

        let mut items = prefix.clone();
        items.push(ConversationItem::Message(user.clone()));
        let history = RequestHistory::first_step(items).expect("以用户消息结尾应通过首步入口");
        assert_eq!(history.prefix(), prefix.as_slice(), "首步前缀应原样保留");
        let RequestTail::User(tail) = history.tail() else {
            panic!("首步结尾应为用户消息")
        };
        assert_eq!(tail.as_message(), &user, "首步应保留用户消息");

        let mut items = prefix.clone();
        items.push(ConversationItem::Step(step.clone()));
        let history =
            RequestHistory::continuation(items).expect("以已完成工具步骤结尾应通过续步入口");
        assert_eq!(history.prefix(), prefix.as_slice(), "续步前缀应原样保留");
        let RequestTail::ToolResults(tail) = history.tail() else {
            panic!("续步结尾应为工具结果")
        };
        assert_eq!(tail.as_step(), &step, "续步应保留完整工具步骤");

        for (label, first, items, expected) in [
            ("首步历史为空", true, vec![], RequestHistoryError::Empty),
            ("续步历史为空", false, vec![], RequestHistoryError::Empty),
            (
                "首步末尾为工具步骤",
                true,
                vec![ConversationItem::Step(step)],
                RequestHistoryError::FirstStepEndsWithStep,
            ),
            (
                "续步末尾为用户消息",
                false,
                vec![ConversationItem::Message(user)],
                RequestHistoryError::ContinuationEndsWithMessage,
            ),
            (
                "首步末尾为系统消息",
                true,
                vec![ConversationItem::Message(NativeMessage::new(
                    MessageRole::System,
                    None,
                    vec![text_part("系统提示")],
                ))],
                RequestHistoryError::UnexpectedUserRole {
                    actual: MessageRole::System,
                },
            ),
            (
                "续步末尾没有工具调用",
                false,
                vec![ConversationItem::Step(text_step("完成正文"))],
                RequestHistoryError::ToolCallCountOutOfRange { actual: 0 },
            ),
        ] {
            let actual = if first {
                RequestHistory::first_step(items)
            } else {
                RequestHistory::continuation(items)
            };
            assert_eq!(actual, Err(expected), "{label}");
        }
    }
}
