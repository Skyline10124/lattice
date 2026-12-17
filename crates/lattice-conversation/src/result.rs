// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 持久结构化工具结果；provider 文本只能在投影边界派生。

use std::collections::BTreeSet;

use crate::{
    BoundToolCall, ImagePlacementError, InvocationId, MessageRole, NativeMessage, SubcallRecord,
    ToolError, ToolResultOutcome, bound_tool_error_message, canonical_json, hex_digest,
    validate_image_placement,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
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
    /// 只在模型上下文中从槽位装入，持久记录与视图回复均不重复编码。
    #[serde(skip)]
    pub subcalls: Vec<SubcallRecord>,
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

/// 返回模型请求和有效上下文计量共用的规范工具结果。
pub fn project_tool_result(result: &StoredToolResult) -> String {
    let content = project_payload(&result.payload);
    if result.subcalls.is_empty() {
        return content;
    }
    // 两段均已按规范编码，按键序拼接，避免再次解析或转义。
    let effects = project_effects(&result.subcalls);
    format!(r#"{{"content":{content},"effects":[{effects}]}}"#)
}

fn project_payload(payload: &ResultPayload) -> String {
    let content = match payload {
        ResultPayload::Succeeded(SuccessContent::Json { value, .. }) => {
            return canonical_json(value);
        }
        ResultPayload::Succeeded(SuccessContent::OutputTooLarge {
            digest,
            byte_length,
        }) => json!({
            "outcome": "succeeded", "content_unavailable": "output_too_large",
            "digest": digest.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "byte_length": byte_length,
        }),
        ResultPayload::Failed(error) => {
            json!({"error":{"code":&error.code, "message": bound_tool_error_message(&error.message)}})
        }
        ResultPayload::Cancelled => json!({"outcome":"cancelled"}),
        ResultPayload::Deadline => json!({"outcome":"deadline"}),
        ResultPayload::NotExecuted => json!({"outcome":"not_executed"}),
        ResultPayload::Indeterminate(cause) => json!({"outcome":"indeterminate","cause":cause}),
    };
    canonical_json(&content)
}

fn project_effects(records: &[SubcallRecord]) -> String {
    let mut items = Vec::new();
    let mut bytes = 2; // 数组的方括号
    let mut omitted = 0usize;
    for record in records {
        let (entries, reason) = record.known_effects();
        if entries.is_empty() && reason.is_none() {
            continue;
        }
        if omitted > 0 {
            omitted += 1;
            continue;
        }
        let mut item = json!({"call": record.call_name(), "effects": entries});
        if let Some(reason) = reason {
            item["incomplete"] = json!(reason);
        }
        let item = canonical_json(&item);
        let size = item.len() + usize::from(!items.is_empty());
        if bytes + size > MAX_TOOL_CONTENT_BYTES {
            omitted = 1;
        } else {
            bytes += size;
            items.push(item);
        }
    }
    // 仅在确实超限时为末条计数腾出空间，回退时计数的位数也可能增加。
    while omitted > 0 {
        let marker = canonical_json(&json!({"omitted": omitted}));
        if bytes + marker.len() + usize::from(!items.is_empty()) <= MAX_TOOL_CONTENT_BYTES {
            items.push(marker);
            break;
        }
        let last = items.pop().expect("空数组能放下省略计数");
        bytes -= last.len() + usize::from(!items.is_empty());
        omitted += 1;
    }
    items.join(",")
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
                subcalls: vec![],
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

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::{
        SubcallChange, SubcallDispatch, SubcallEffect, SubcallEffects, SubcallOutcome, SubcallStage,
    };
    use serde_json::json;

    fn result() -> StoredToolResult {
        StoredToolResult {
            subcalls: vec![],
            invocation_id: InvocationId::parse("11111111-1111-4111-8111-111111111111").unwrap(),
            name: "act".into(),
            payload: ResultPayload::Deadline,
        }
    }

    fn record(ordinal: u32, method: &str, stage: SubcallStage) -> SubcallRecord {
        let mut record = SubcallDispatch::new("dev".into(), "fs".into(), method.into(), &json!({}))
            .into_record(ordinal);
        record.stage = stage;
        record
    }

    fn settled(effects: SubcallEffects) -> SubcallStage {
        SubcallStage::Settled {
            outcome: SubcallOutcome::Succeeded {
                content_bytes: Some(2),
            },
            effects,
        }
    }

    #[test]
    fn project_tool_result_wraps_content_even_when_all_effects_are_omitted() {
        let mut result = result();
        assert_eq!(project_tool_result(&result), r#"{"outcome":"deadline"}"#);
        result.subcalls.push(record(
            0,
            "read",
            SubcallStage::Settled {
                outcome: SubcallOutcome::Failed {
                    error: Some(ToolError {
                        code: "not_executed".into(),
                        message: "未执行".into(),
                    }),
                },
                effects: SubcallEffects::Complete { entries: vec![] },
            },
        ));
        assert_eq!(
            project_tool_result(&result),
            r#"{"content":{"outcome":"deadline"},"effects":[]}"#
        );
    }

    fn writes(target: String) -> Vec<SubcallEffect> {
        vec![SubcallEffect {
            handle: "fs".into(),
            kind: "file".into(),
            changes: vec![SubcallChange {
                action: "write".into(),
                target,
                residue: "none".into(),
            }],
        }]
    }

    #[test]
    fn project_tool_result_lists_known_changes_and_first_incomplete_reason_in_order() {
        let entries = writes("x".into());
        let mut result = result();
        result.payload = ResultPayload::Indeterminate(IndeterminateCause::Reported);
        result.subcalls = vec![
            record(
                0,
                "a",
                settled(SubcallEffects::Complete {
                    entries: entries.clone(),
                }),
            ),
            record(
                1,
                "b",
                settled(SubcallEffects::Truncated {
                    entries: entries.clone(),
                }),
            ),
            record(2, "c", settled(SubcallEffects::Unavailable)),
            record(
                3,
                "d",
                SubcallStage::Settled {
                    outcome: SubcallOutcome::Indeterminate,
                    effects: SubcallEffects::Truncated { entries },
                },
            ),
        ];
        assert_eq!(
            project_tool_result(&result),
            concat!(
                r#"{"content":{"cause":"reported","outcome":"indeterminate"},"effects":["#,
                r#"{"call":"dev.fs.a","effects":[{"changes":[{"action":"write","residue":"none","target":"x"}],"handle":"fs","kind":"file"}]},"#,
                r#"{"call":"dev.fs.b","effects":[{"changes":[{"action":"write","residue":"none","target":"x"}],"handle":"fs","kind":"file"}],"incomplete":"truncated"},"#,
                r#"{"call":"dev.fs.c","effects":[],"incomplete":"unavailable"},"#,
                r#"{"call":"dev.fs.d","effects":[{"changes":[{"action":"write","residue":"none","target":"x"}],"handle":"fs","kind":"file"}],"incomplete":"indeterminate"}]}"#,
            )
        );
        result.payload = ResultPayload::Indeterminate(IndeterminateCause::NoResult);
        result.subcalls = vec![record(0, "e", SubcallStage::Dispatched)];
        assert_eq!(
            project_tool_result(&result),
            r#"{"content":{"cause":"no_result","outcome":"indeterminate"},"effects":[{"call":"dev.fs.e","effects":[],"incomplete":"indeterminate"}]}"#
        );
    }

    #[test]
    fn project_tool_result_retains_longest_prefix_including_omission_count() {
        let mut result = result();
        // 前 127 项各占 512 字节（含逗号），末项少一字节，连同方括号恰好 64 KiB。
        let template = r#"{"call":"dev.fs.write","effects":[{"changes":[{"action":"write","residue":"none","target":"@"}],"handle":"fs","kind":"file"}]}"#;
        let mut items = Vec::new();
        for i in 0..128 {
            let path = format!("{i:03}/{}", "dir/".repeat(64));
            let padding = 512 - template.len() - path.len() - usize::from(i == 127);
            let target = path + &"x".repeat(padding);
            items.push(template.replace('@', &target));
            result.subcalls.push(record(
                i,
                "write",
                settled(SubcallEffects::Complete {
                    entries: writes(target),
                }),
            ));
        }
        let prefix = r#"{"content":{"outcome":"deadline"},"effects":"#;
        let full = format!("[{}]", items.join(","));
        assert_eq!(full.len(), 65_536);
        assert_eq!(project_tool_result(&result), format!("{prefix}{full}}}"));

        // 增加一项后还要退回原末项，给省略计数腾出空间。
        result
            .subcalls
            .push(record(128, "read", settled(SubcallEffects::Unavailable)));
        let head = items[..127].join(",");
        assert_eq!(
            project_tool_result(&result),
            format!(r#"{prefix}[{head},{{"omitted":2}}]}}"#)
        );
    }
}
