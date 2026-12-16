// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 持久结构化工具结果；provider 文本只能在投影边界派生。

use std::collections::BTreeSet;

use crate::hex_digest;
use crate::{
    BoundToolCall, ImagePlacementError, InvocationId, MessageRole, NativeMessage, ToolError,
    ToolResultOutcome, validate_image_placement,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_TOOL_CONTENT_BYTES: usize = 65_536;

/// 保持既有结果摘要的域分离和规范字节长度编码。
pub fn tool_content_digest(canonical_content: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"lattice-tool-content-digest-v1\0");
    hasher.update((canonical_content.len() as u64).to_be_bytes());
    hasher.update(canonical_content.as_bytes());
    hasher.finalize().into()
}

/// 已越过 Started 却没有确定结果的原因；外部效果未知。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndeterminateCause {
    /// Step 停止或进程退出时尚未取得结果，由阶段推导。
    NoResult,
    /// 执行器报告结果不确定。
    Reported,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredToolResult {
    pub invocation_id: InvocationId,
    pub name: String,
    pub payload: ResultPayload,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ResultPayload {
    /// 执行器返回 JSON。
    Succeeded(SuccessContent),
    /// 执行器返回 `ToolError`。
    Failed(ToolError),
    Cancelled,
    Deadline,
    /// 从未交给执行器。不带原因：为什么停记在 Step 的结束原因里。
    NotExecuted,
    /// 已越过 Started，效果未知。
    Indeterminate(IndeterminateCause),
}
impl ResultPayload {
    pub fn outcome(&self) -> ToolResultOutcome {
        match self {
            Self::Succeeded(_) => ToolResultOutcome::Succeeded,
            Self::Failed(_) => ToolResultOutcome::Failed,
            Self::Cancelled => ToolResultOutcome::Cancelled,
            Self::Deadline => ToolResultOutcome::Deadline,
            Self::NotExecuted => ToolResultOutcome::NotExecuted,
            Self::Indeterminate(_) => ToolResultOutcome::Indeterminate,
        }
    }
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SuccessContent {
    Json {
        value: serde_json::Value,
        #[serde(with = "hex_digest")]
        digest: [u8; 32],
        byte_length: u64,
    },
    OutputTooLarge {
        #[serde(with = "hex_digest")]
        digest: [u8; 32],
        byte_length: u64,
    },
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepContent {
    pub assistant: NativeMessage<BoundToolCall>,
    pub results: Vec<StoredToolResult>,
}

/// 步骤内部的助手消息或工具调用与结果配对不合法。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum StepPairingError {
    #[error("助手消息角色必须为 assistant")]
    UnexpectedAssistantRole { actual: MessageRole },
    #[error("助手消息图片位置无效：{0}")]
    InvalidAssistantImage(#[from] ImagePlacementError),
    #[error("工具调用数量（{calls}）与结果数量（{results}）不一致")]
    ResultCountMismatch { calls: usize, results: usize },
    #[error("第 {ordinal} 个工具调用与结果身份或工具名不匹配")]
    ResultMismatch {
        /// 从 1 开始的调用序号。
        ordinal: usize,
    },
    #[error("步骤内出现重复的工具调用 InvocationId({invocation})")]
    DuplicateInvocationId { invocation: InvocationId },
}

/// 按调用顺序核验步骤内部配对，不限制调用数量或结果结局。
pub fn validate_step_pairing(step: &StepContent) -> Result<(), StepPairingError> {
    if step.assistant.role != MessageRole::Assistant {
        return Err(StepPairingError::UnexpectedAssistantRole {
            actual: step.assistant.role,
        });
    }
    validate_image_placement(&step.assistant)?;

    let calls: Vec<_> = step.assistant.tool_calls().collect();
    if calls.len() != step.results.len() {
        return Err(StepPairingError::ResultCountMismatch {
            calls: calls.len(),
            results: step.results.len(),
        });
    }
    let mut seen = BTreeSet::new();
    for (index, ((_, call), result)) in calls.into_iter().zip(&step.results).enumerate() {
        if call.invocation_id != result.invocation_id || call.name != result.name {
            return Err(StepPairingError::ResultMismatch { ordinal: index + 1 });
        }
        if !seen.insert(call.invocation_id) {
            return Err(StepPairingError::DuplicateInvocationId {
                invocation: call.invocation_id,
            });
        }
    }
    Ok(())
}

macro_rules! redacted_debug { ($($ty:ty),+ $(,)?) => {$ (
    impl std::fmt::Debug for $ty {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(concat!(stringify!($ty), " { … }"))
        }
    }
)+}; }
pub(crate) use redacted_debug;
redacted_debug!(StoredToolResult, ResultPayload, SuccessContent, StepContent);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ImageMediaType, ImagePlacementError, ImageRef, MessagePart, MessageRole, MessageSemantic,
        ModelMessageAddress, SessionId, ToolCallAddress, TurnId, UnboundToolCall,
    };
    use serde_json::json;

    #[test]
    fn step_pairing_validates_roles_images_counts_slots_and_duplicate_ids() {
        let invocation =
            InvocationId::parse("11111111-1111-4111-8111-111111111111").expect("调用身份应合法");
        let other_invocation =
            InvocationId::parse("22222222-2222-4222-9222-222222222222").expect("调用身份应合法");
        let mut valid = StepContent {
            assistant: NativeMessage::new(MessageRole::Assistant, None, vec![]),
            results: vec![],
        };
        for (index, id) in [invocation, other_invocation].into_iter().enumerate() {
            let call = UnboundToolCall {
                provider_call_id: None,
                name: "read_file".into(),
                arguments: json!({"path": index.to_string()}),
            }
            .bind(
                id,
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
            valid
                .assistant
                .parts
                .push(MessagePart::semantic_only(MessageSemantic::ToolCall {
                    call,
                }));
            valid.results.push(StoredToolResult {
                invocation_id: id,
                name: "read_file".into(),
                payload: ResultPayload::NotExecuted,
            });
        }
        let mut wrong_role = valid.clone();
        wrong_role.assistant.role = MessageRole::User;
        let mut invalid_image = valid.clone();
        invalid_image.assistant.parts.insert(
            1,
            MessagePart::semantic_only(MessageSemantic::Image {
                image: ImageRef {
                    sha256: [1; 32],
                    media_type: ImageMediaType::Png,
                    byte_length: 64,
                },
            }),
        );
        let mut count_mismatch = valid.clone();
        count_mismatch.results.pop();
        let mut slot_mismatch = valid.clone();
        slot_mismatch.results[1].name = "write_file".into();
        let mut swapped = valid.clone();
        swapped.results.swap(0, 1);
        let mut duplicate = valid.clone();
        if let MessageSemantic::ToolCall { call } = &mut duplicate.assistant.parts[1].semantic {
            call.invocation_id = invocation;
        }
        duplicate.results[1].invocation_id = invocation;

        for (label, step, expected) in [
            ("两个调用完整配对", valid, Ok(())),
            (
                "助手角色错误",
                wrong_role,
                Err(StepPairingError::UnexpectedAssistantRole {
                    actual: MessageRole::User,
                }),
            ),
            (
                "助手包含图片",
                invalid_image,
                Err(StepPairingError::InvalidAssistantImage(
                    ImagePlacementError::DisallowedRole {
                        role: MessageRole::Assistant,
                        part: 2,
                    },
                )),
            ),
            (
                "结果数量不符",
                count_mismatch,
                Err(StepPairingError::ResultCountMismatch {
                    calls: 2,
                    results: 1,
                }),
            ),
            (
                "第二个槽位不匹配",
                slot_mismatch,
                Err(StepPairingError::ResultMismatch { ordinal: 2 }),
            ),
            (
                "结果顺序与调用不一致",
                swapped,
                Err(StepPairingError::ResultMismatch { ordinal: 1 }),
            ),
            (
                "步内身份重复",
                duplicate,
                Err(StepPairingError::DuplicateInvocationId { invocation }),
            ),
        ] {
            assert_eq!(validate_step_pairing(&step), expected, "{label}");
        }
    }
}
