// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! `lattice-context` 领域行为与逐字节黄金测试（ADR 0014）。

use std::collections::BTreeMap;
use std::str::FromStr;

use lattice_context::{
    Channel, ChannelError, ContextCursor, ContextEdit, ContextError, ContextInput,
    ContextInspection, ContextOp, ContextText, EffectiveEntrySummary, EmptyContextOpError,
    InvalidUserMessageError, MAX_CHANNEL_BYTES, NodeStatus, NormalizedUserMessage, OperatedNode,
    PathNodeKind, PathRecord, TextBoundError, ToolResultOutcome, ToolResultText, resolve,
};
use lattice_conversation::{
    BoundToolCall, ConversationItem, ImageMediaType, ImageRef, IndeterminateCause, InvocationId,
    MAX_IMAGE_BYTES, MAX_TOOL_CONTENT_BYTES, MAX_USER_TEXT_BYTES, MessagePart, MessageRole,
    MessageSemantic, ModelMessageAddress, NativeMessage, NodeId, OpaqueProviderState, Protocol,
    ProviderId, ReplayOrigin, ResultPayload, SessionId, StepContent, StoredToolResult,
    SuccessContent, ToolCallAddress, ToolError, TurnId, UnboundToolCall, UserInputError,
    canonical_json, tool_content_digest,
};
use serde_json::{Value, json};

const SESSION_ID: &str = "3f8b2c1a7d4e4f5a8b9c0d1e2f3a4b5c";
const TURN_ID: &str = "3f8b2c1a-7d4e-4f5a-8b9c-0d1e2f3a4b5c";
const INV_1: &str = "11111111-1111-4111-8111-111111111111";
const INV_2: &str = "22222222-2222-4222-9222-222222222222";
const INV_3: &str = "33333333-3333-4333-a333-333333333333";

fn ch(raw: &str) -> Channel {
    Channel::parse(raw).expect("测试用 Channel 应合法")
}

fn inv(raw: &str) -> InvocationId {
    InvocationId::parse(raw).expect("测试用 InvocationId 应合法")
}

fn img(tag: u8, byte_length: u64) -> ImageRef {
    ImageRef {
        sha256: [tag; 32],
        media_type: ImageMediaType::Png,
        byte_length,
    }
}

fn text_sem(s: &str) -> MessageSemantic<BoundToolCall> {
    MessageSemantic::Text { text: s.to_owned() }
}

fn image_sem(image: ImageRef) -> MessageSemantic<BoundToolCall> {
    MessageSemantic::Image { image }
}

fn text_part(s: &str) -> MessagePart<BoundToolCall> {
    MessagePart::semantic_only(text_sem(s))
}

fn reasoning_part(s: &str, replay: Option<&str>) -> MessagePart<BoundToolCall> {
    MessagePart {
        semantic: MessageSemantic::Reasoning { text: s.to_owned() },
        replay_state: replay.map(|r| OpaqueProviderState::new(r).expect("合法回放状态")),
    }
}

fn sample_origin() -> ReplayOrigin {
    ReplayOrigin {
        protocol: Protocol::GenerateContent,
        provider_id: ProviderId::parse("google").expect("合法 provider id"),
    }
}

fn bound_call(
    invocation: InvocationId,
    name: &str,
    part_ordinal: u32,
    args: Value,
) -> BoundToolCall {
    UnboundToolCall {
        provider_call_id: Some(format!("call_{name}_{part_ordinal}")),
        name: name.to_owned(),
        arguments: args,
    }
    .bind(
        invocation,
        ToolCallAddress {
            message: ModelMessageAddress {
                session_id: SessionId::parse(SESSION_ID).expect("合法 SessionId"),
                turn_id: TurnId::parse(TURN_ID).expect("合法 TurnId"),
                model_step_ordinal: 0,
            },
            part_ordinal,
        },
    )
}

fn json_result(invocation: InvocationId, name: &str, value: Value) -> StoredToolResult {
    let bytes = canonical_json(&value);
    StoredToolResult {
        invocation_id: invocation,
        name: name.to_owned(),
        payload: ResultPayload::Succeeded(SuccessContent::Json {
            value,
            digest: tool_content_digest(&bytes),
            byte_length: bytes.len() as u64,
        }),
    }
}

fn step_with_parts(
    origin: Option<ReplayOrigin>,
    parts: Vec<MessagePart<BoundToolCall>>,
    results: Vec<StoredToolResult>,
) -> StepContent {
    StepContent {
        assistant: NativeMessage::new(MessageRole::Assistant, origin, parts),
        results,
    }
}

// ============================================================================
// 1. Channel 解析、边界与 serde
// ============================================================================

#[test]
fn channel_accepts_valid_values_and_rejects_invalid_ones_in_parse_and_serde() {
    let max_ascii = "a".repeat(MAX_CHANNEL_BYTES);
    let max_utf8 = format!("{}a", "中".repeat(MAX_CHANNEL_BYTES / 3));
    assert_eq!(max_utf8.len(), MAX_CHANNEL_BYTES);

    for raw in [
        "tui",
        "tui/comment",
        "cli",
        "im/telegram:123456",
        "doc:path with spaces.md",
        "web:https://example.com/?a=1&b=\"2\"<3>",
        "中文通道",
        &max_ascii,
        &max_utf8,
    ] {
        let parsed = Channel::parse(raw).expect("合法 Channel 应解析成功");
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(parsed.to_string(), raw);
        assert_eq!(parsed, raw);
        assert_eq!(parsed, *raw);
        assert_eq!(Channel::from_str(raw), Ok(parsed.clone()));
        assert_eq!(
            std::borrow::Borrow::<str>::borrow(&parsed),
            raw,
            "Borrow<str> 应返回原文"
        );
        assert_eq!(parsed.as_ref(), raw, "AsRef<str> 应返回原文");

        let json = serde_json::to_string(&parsed).expect("Channel 序列化应成功");
        let back: Channel = serde_json::from_str(&json).expect("Channel 反序列化应成功");
        assert_eq!(back, parsed, "Channel 透明 JSON 往返应相等");
    }

    let over_ascii = "a".repeat(MAX_CHANNEL_BYTES + 1);
    let over_utf8 = "中".repeat(MAX_CHANNEL_BYTES / 3 + 1);
    assert_eq!(over_utf8.len(), 258);

    for (raw, expected) in [
        ("", ChannelError::Empty),
        (
            over_ascii.as_str(),
            ChannelError::TooLong {
                actual: MAX_CHANNEL_BYTES + 1,
            },
        ),
        (over_utf8.as_str(), ChannelError::TooLong { actual: 258 }),
        ("tui\nline", ChannelError::ControlCharacter),
        ("tui\rline", ChannelError::ControlCharacter),
        ("tui\tline", ChannelError::ControlCharacter),
        ("tui\0null", ChannelError::ControlCharacter),
        ("tui\u{007f}", ChannelError::ControlCharacter),
        ("tui\u{0085}", ChannelError::ControlCharacter),
        ("tui\u{2028}", ChannelError::ControlCharacter),
        ("tui\u{2029}", ChannelError::ControlCharacter),
        ("\n", ChannelError::ControlCharacter),
        (" tui", ChannelError::SurroundingWhitespace),
        ("tui ", ChannelError::SurroundingWhitespace),
        (" ", ChannelError::SurroundingWhitespace),
        ("\u{3000}tui", ChannelError::SurroundingWhitespace),
        ("tui\u{00a0}", ChannelError::SurroundingWhitespace),
    ] {
        assert_eq!(
            Channel::parse(raw),
            Err(expected),
            "非法 Channel {raw:?} 应返回预期错误"
        );
        let raw_json = serde_json::to_string(raw).expect("字符串序列化");
        assert!(
            serde_json::from_str::<Channel>(&raw_json).is_err(),
            "Channel 反序列化必须拒绝 {raw:?}"
        );
    }
}

// ============================================================================
// 2. 强类型载体与反序列化边界（NormalizedUserMessage / ContextText / ToolResultText / ContextInput / ContextOp）
// ============================================================================

#[test]
fn normalized_user_message_enforces_invariants_on_rust_and_json_boundaries() {
    let from_parts = NormalizedUserMessage::from_parts(vec![
        text_sem(""),
        text_sem("前"),
        text_sem("后"),
        image_sem(img(1, 128)),
    ])
    .expect("合法多片段应规范化成功");
    assert_eq!(from_parts.as_message().parts.len(), 2);

    let encoded = serde_json::to_string(&from_parts).expect("序列化成功");
    let decoded: NormalizedUserMessage =
        serde_json::from_str(&encoded).expect("合法规范化消息反序列化应成功");
    assert_eq!(decoded, from_parts);

    // 非 User 角色
    let assistant_msg = NativeMessage::new(MessageRole::Assistant, None, vec![text_part("hi")]);
    assert_eq!(
        NormalizedUserMessage::try_from_message(assistant_msg.clone()),
        Err(InvalidUserMessageError::UnexpectedRole {
            actual: MessageRole::Assistant
        })
    );
    assert!(
        serde_json::from_str::<NormalizedUserMessage>(
            &serde_json::to_string(&assistant_msg).unwrap()
        )
        .is_err(),
        "反序列化必须拒绝非 User 角色"
    );

    // 携带 provider_origin
    let with_origin = NativeMessage::new(
        MessageRole::User,
        Some(sample_origin()),
        vec![text_part("hi")],
    );
    assert_eq!(
        NormalizedUserMessage::try_from_message(with_origin.clone()),
        Err(InvalidUserMessageError::UnexpectedProviderOrigin)
    );
    assert!(
        serde_json::from_str::<NormalizedUserMessage>(
            &serde_json::to_string(&with_origin).unwrap()
        )
        .is_err(),
        "反序列化必须拒绝非空 provider_origin"
    );

    // 携带 replay_state
    let with_replay = NativeMessage::new(
        MessageRole::User,
        None,
        vec![MessagePart {
            semantic: text_sem("hi"),
            replay_state: Some(OpaqueProviderState::new("sig").unwrap()),
        }],
    );
    assert_eq!(
        NormalizedUserMessage::try_from_message(with_replay.clone()),
        Err(InvalidUserMessageError::UnexpectedReplayState { part: 1 })
    );
    assert!(
        serde_json::from_str::<NormalizedUserMessage>(
            &serde_json::to_string(&with_replay).unwrap()
        )
        .is_err(),
        "反序列化必须拒绝携带 replay_state 的片段"
    );

    // 未规范化：空文本与未合并相邻文本
    for (label, parts) in [
        ("空文本片段", vec![text_part(""), text_part("ok")]),
        ("未合并相邻文本", vec![text_part("a"), text_part("b")]),
    ] {
        let msg = NativeMessage::new(MessageRole::User, None, parts);
        assert_eq!(
            NormalizedUserMessage::try_from_message(msg.clone()),
            Err(InvalidUserMessageError::NotNormalized),
            "{label} 必须被拒绝"
        );
        assert!(
            serde_json::from_str::<NormalizedUserMessage>(&serde_json::to_string(&msg).unwrap())
                .is_err(),
            "反序列化必须拒绝{label}"
        );
    }

    // 委托 normalize_user_message 拒绝空消息、非法片段与上限越界（四项精确边界由 lattice-conversation 锁定）
    let empty_msg = NativeMessage::new(MessageRole::User, None, vec![]);
    assert_eq!(
        NormalizedUserMessage::try_from_message(empty_msg),
        Err(InvalidUserMessageError::InvalidInput(UserInputError::Empty))
    );

    let reasoning_msg = NativeMessage::new(
        MessageRole::User,
        None,
        vec![reasoning_part("secret", None)],
    );
    assert_eq!(
        NormalizedUserMessage::try_from_message(reasoning_msg),
        Err(InvalidUserMessageError::InvalidInput(
            UserInputError::UnsupportedPart { part: 1 }
        ))
    );

    let oversized_text = NativeMessage::new(
        MessageRole::User,
        None,
        vec![text_part(&"x".repeat(MAX_USER_TEXT_BYTES + 1))],
    );
    assert_eq!(
        NormalizedUserMessage::try_from_message(oversized_text),
        Err(InvalidUserMessageError::InvalidInput(
            UserInputError::TextTooLarge {
                actual: MAX_USER_TEXT_BYTES + 1
            }
        ))
    );

    let oversized_image = NativeMessage::new(
        MessageRole::User,
        None,
        vec![MessagePart::semantic_only(image_sem(img(
            1,
            MAX_IMAGE_BYTES as u64 + 1,
        )))],
    );
    assert_eq!(
        NormalizedUserMessage::try_from_message(oversized_image),
        Err(InvalidUserMessageError::InvalidInput(
            UserInputError::InvalidImageLength {
                image: 1,
                actual: MAX_IMAGE_BYTES as u64 + 1
            }
        ))
    );
}

#[test]
fn context_text_and_tool_result_text_enforce_exact_byte_bounds() {
    // ContextText：非空（空白保留不裁剪），上限 MAX_USER_TEXT_BYTES
    assert_eq!(ContextText::new(""), Err(TextBoundError::Empty));
    let ws = ContextText::new(" \n\t ").expect("空白文本应原样保留");
    assert_eq!(ws.as_str(), " \n\t ");

    let max_ctx = "a".repeat(MAX_USER_TEXT_BYTES);
    assert!(ContextText::new(max_ctx).is_ok(), "恰好 2 MiB 应通过");
    let over_ctx = "a".repeat(MAX_USER_TEXT_BYTES + 1);
    assert_eq!(
        ContextText::new(over_ctx.clone()),
        Err(TextBoundError::TooLarge {
            limit: MAX_USER_TEXT_BYTES,
            actual: MAX_USER_TEXT_BYTES + 1,
        })
    );
    assert!(
        serde_json::from_str::<ContextText>("\"\"").is_err(),
        "ContextText 反序列化必须拒绝空串"
    );
    assert!(
        serde_json::from_str::<ContextText>(&serde_json::to_string(&over_ctx).unwrap()).is_err(),
        "ContextText 反序列化必须拒绝超限文本"
    );

    // ToolResultText：按 canonical_json(&Value::String(text)).len() <= MAX_TOOL_CONTENT_BYTES 核验
    assert_eq!(ToolResultText::new(""), Err(TextBoundError::Empty));

    // 纯 ASCII：加两端引号恰好 65,536 字节通过，多 1 字节拒绝
    let exact_ascii = "a".repeat(MAX_TOOL_CONTENT_BYTES - 2);
    assert_eq!(
        canonical_json(&Value::String(exact_ascii.clone())).len(),
        MAX_TOOL_CONTENT_BYTES
    );
    assert!(
        ToolResultText::new(exact_ascii).is_ok(),
        "规范 JSON 恰好 65,536 字节的 ToolResultText 应通过"
    );

    let over_ascii = "a".repeat(MAX_TOOL_CONTENT_BYTES - 1);
    assert_eq!(
        ToolResultText::new(over_ascii.clone()),
        Err(TextBoundError::TooLarge {
            limit: MAX_TOOL_CONTENT_BYTES,
            actual: MAX_TOOL_CONTENT_BYTES + 1,
        })
    );
    assert!(
        serde_json::from_str::<ToolResultText>(&serde_json::to_string(&over_ascii).unwrap())
            .is_err(),
        "ToolResultText 反序列化必须按规范 JSON 字节拒绝超限文本"
    );

    // 转义膨胀场景：换行符 `\n` 在 JSON 中占 2 字节（`\n`），32,767 个换行加引号恰好 65,536 字节
    let exact_newlines = "\n".repeat((MAX_TOOL_CONTENT_BYTES - 2) / 2);
    assert_eq!(
        canonical_json(&Value::String(exact_newlines.clone())).len(),
        MAX_TOOL_CONTENT_BYTES
    );
    assert!(
        ToolResultText::new(exact_newlines).is_ok(),
        "含转义换行且规范 JSON 恰好 65,536 字节应通过"
    );

    let over_newlines = "\n".repeat((MAX_TOOL_CONTENT_BYTES - 2) / 2 + 1);
    assert_eq!(
        ToolResultText::new(over_newlines),
        Err(TextBoundError::TooLarge {
            limit: MAX_TOOL_CONTENT_BYTES,
            actual: MAX_TOOL_CONTENT_BYTES + 2,
        }),
        "原文未超限但 JSON 转义后超限的 ToolResultText 必须拒绝"
    );
}

#[test]
fn context_input_op_and_all_edit_variants_golden_json_and_strict_rejection() {
    let image = ImageRef {
        sha256: [0xab; 32],
        media_type: ImageMediaType::Webp,
        byte_length: 2048,
    };
    let input = ContextInput::new(ch("tui/comment"), vec![text_sem("批注内容")])
        .expect("合法 ContextInput 应构造成功");
    let input_json = serde_json::to_string(&input).expect("ContextInput 序列化");
    assert_eq!(
        input_json,
        r#"{"channel":"tui/comment","message":{"role":"user","provider_origin":null,"parts":[{"semantic":{"text":{"text":"批注内容"}},"replay_state":null}]}}"#,
        "ContextInput 逐字节 JSON 输出不匹配"
    );
    assert_eq!(
        serde_json::from_str::<ContextInput>(&input_json).expect("ContextInput 反序列化"),
        input
    );
    assert!(
        serde_json::from_str::<ContextInput>(
            r#"{"channel":"tui","message":{"role":"user","provider_origin":null,"parts":[{"semantic":{"text":{"text":"ok"}},"replay_state":null}]},"extra":1}"#
        )
        .is_err(),
        "ContextInput 必须拒绝未知字段"
    );

    // 空编辑列表拒绝
    assert_eq!(ContextOp::new(ch("cli"), vec![]), Err(EmptyContextOpError));
    assert!(
        serde_json::from_str::<ContextOp>(r#"{"channel":"cli","edits":[]}"#).is_err(),
        "ContextOp 反序列化必须拒绝空编辑列表"
    );
    assert!(
        serde_json::from_str::<ContextOp>(
            r#"{"channel":"cli","edits":[{"kind":"omit_node","node":1}],"extra":true}"#
        )
        .is_err(),
        "ContextOp 反序列化必须拒绝未知字段"
    );

    // 全部 7 种 ContextEdit 变体的精确 JSON 形态与往返
    let op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_node(NodeId(1)),
            ContextEdit::replace_input(NodeId(2), vec![text_sem("新输入")]).unwrap(),
            ContextEdit::replace_step(NodeId(3), "精简结论").unwrap(),
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::replace_tool_result(inv(INV_2), "精简结果").unwrap(),
            ContextEdit::strip_reasoning(NodeId(4)),
            ContextEdit::replace_image(NodeId(5), image, Some("已替换为说明".to_owned())).unwrap(),
            ContextEdit::replace_image(NodeId(6), image, None).unwrap(),
        ],
    )
    .expect("合法 ContextOp 应构造成功");

    let op_value = serde_json::to_value(&op).expect("ContextOp 序列化为 Value");
    let sha_hex = "ab".repeat(32);
    assert_eq!(
        op_value,
        json!({
            "channel": "cli",
            "edits": [
                { "kind": "omit_node", "node": 1 },
                {
                    "kind": "replace_input",
                    "node": 2,
                    "message": {
                        "role": "user",
                        "provider_origin": null,
                        "parts": [{ "semantic": { "text": { "text": "新输入" } }, "replay_state": null }]
                    }
                },
                { "kind": "replace_step", "node": 3, "text": "精简结论" },
                { "kind": "omit_invocation", "invocation": INV_1 },
                { "kind": "replace_tool_result", "invocation": INV_2, "text": "精简结果" },
                { "kind": "strip_reasoning", "node": 4 },
                {
                    "kind": "replace_image",
                    "node": 5,
                    "image": { "sha256": sha_hex, "media_type": "webp", "byte_length": 2048 },
                    "text": "已替换为说明"
                },
                {
                    "kind": "replace_image",
                    "node": 6,
                    "image": { "sha256": sha_hex, "media_type": "webp", "byte_length": 2048 },
                    "text": null
                }
            ]
        }),
        "ContextOp 与全部 ContextEdit 变体的 JSON 形状不匹配"
    );
    let back: ContextOp = serde_json::from_value(op_value).expect("ContextOp 反序列化");
    assert_eq!(back, op, "ContextOp JSON 往返应相等");

    assert!(
        serde_json::from_str::<ContextEdit>(r#"{"kind":"omit_node","node":1,"extra":1}"#).is_err(),
        "ContextEdit 必须拒绝未知字段"
    );
}

// ============================================================================
// 3. resolve() 路径入场校验、错误顺序、状态演进与 validate_op 只读一致性
// ============================================================================

#[test]
fn resolve_validates_path_uniqueness_and_step_entrance_invariants() {
    let input = ContextInput::new(ch("tui"), vec![text_sem("你好")]).unwrap();
    let op = ContextOp::new(ch("cli"), vec![ContextEdit::omit_node(NodeId(1))]).unwrap();

    // NodeId 重复（涵盖 Input / Step / Op）
    assert_eq!(
        resolve(&[
            PathRecord::Input {
                id: NodeId(1),
                input: &input,
            },
            PathRecord::Op {
                id: NodeId(1),
                op: &op,
            },
        ]),
        Err(ContextError::DuplicateNodeId { node: NodeId(1) })
    );

    // Step 角色非 Assistant
    let wrong_role = StepContent {
        assistant: NativeMessage::new(MessageRole::User, None, vec![text_part("假助手")]),
        results: vec![],
    };
    assert!(matches!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: wrong_role,
        }]),
        Err(ContextError::InvalidStep {
            node: NodeId(2),
            ..
        })
    ));

    // Step 助手消息含图片（validate_image_placement 拒绝）
    let image_in_assistant = step_with_parts(
        None,
        vec![MessagePart::semantic_only(image_sem(img(1, 64)))],
        vec![],
    );
    assert!(matches!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: image_in_assistant,
        }]),
        Err(ContextError::InvalidStep {
            node: NodeId(2),
            ..
        })
    ));

    // Step 工具调用与结果数量不一致
    let call_1 = bound_call(inv(INV_1), "read_file", 0, json!({"path": "a.rs"}));
    let count_mismatch = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_1.clone(),
        })],
        vec![],
    );
    assert!(matches!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: count_mismatch,
        }]),
        Err(ContextError::InvalidStep {
            node: NodeId(2),
            ..
        })
    ));

    // Step 工具调用与结果名称不匹配
    let name_mismatch = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_1.clone(),
        })],
        vec![json_result(inv(INV_1), "write_file", json!("ok"))],
    );
    assert!(matches!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: name_mismatch,
        }]),
        Err(ContextError::InvalidStep {
            node: NodeId(2),
            ..
        })
    ));

    // Step 工具调用与结果 InvocationId 不匹配
    let id_mismatch = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_1.clone(),
        })],
        vec![json_result(inv(INV_2), "read_file", json!("ok"))],
    );
    assert!(matches!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: id_mismatch,
        }]),
        Err(ContextError::InvalidStep {
            node: NodeId(2),
            ..
        })
    ));

    // 同一步内 InvocationId 重复
    let dup_in_step = step_with_parts(
        None,
        vec![
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_1.clone(),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv(INV_1), "read_file", 1, json!({"path": "b.rs"})),
            }),
        ],
        vec![
            json_result(inv(INV_1), "read_file", json!("a")),
            json_result(inv(INV_1), "read_file", json!("b")),
        ],
    );
    assert_eq!(
        resolve(&[PathRecord::Step {
            id: NodeId(2),
            content: dup_in_step,
        }]),
        Err(ContextError::DuplicateInvocationId {
            invocation: inv(INV_1),
        })
    );

    // 跨两个 Step 的 InvocationId 重复
    let valid_step_1 = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_1.clone(),
        })],
        vec![json_result(inv(INV_1), "read_file", json!("a"))],
    );
    let valid_step_2 = valid_step_1.clone();
    assert_eq!(
        resolve(&[
            PathRecord::Step {
                id: NodeId(2),
                content: valid_step_1,
            },
            PathRecord::Step {
                id: NodeId(3),
                content: valid_step_2,
            },
        ]),
        Err(ContextError::DuplicateInvocationId {
            invocation: inv(INV_1),
        })
    );
}

#[test]
fn resolve_and_validate_op_enforce_four_stage_error_precedence() {
    let img_a = img(1, 100);
    let img_b = img(2, 200);
    let input = ContextInput::new(ch("tui"), vec![text_sem("问"), image_sem(img_a)]).unwrap();
    let call_1 = bound_call(inv(INV_1), "read_file", 0, json!({"path": "a.rs"}));
    let call_2 = bound_call(inv(INV_2), "list_dir", 1, json!({"path": "."}));
    let step = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("思考", Some("rsig")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_1 }),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_2 }),
            text_part("答"),
        ],
        vec![
            json_result(inv(INV_1), "read_file", json!("文件内容")),
            json_result(inv(INV_2), "list_dir", json!(["a.rs"])),
        ],
    );
    let op_3 = ContextOp::new(ch("cli"), vec![ContextEdit::strip_reasoning(NodeId(2))]).unwrap();

    // 1) 前置存在性：引用尚未出现的未来节点、根节点 0、以及 Op 引用自身 NodeId 均报 UnknownNode
    let self_ref_op = ContextOp::new(ch("cli"), vec![ContextEdit::omit_node(NodeId(3))]).unwrap();
    assert_eq!(
        resolve(&[
            PathRecord::Input {
                id: NodeId(1),
                input: &input,
            },
            PathRecord::Op {
                id: NodeId(3),
                op: &self_ref_op,
            },
        ]),
        Err(ContextError::UnknownNode { node: NodeId(3) }),
        "Op 引用自身 NodeId 应按前置不存在报 UnknownNode"
    );

    let future_inv_op =
        ContextOp::new(ch("cli"), vec![ContextEdit::omit_invocation(inv(INV_1))]).unwrap();
    assert_eq!(
        resolve(&[
            PathRecord::Op {
                id: NodeId(1),
                op: &future_inv_op,
            },
            PathRecord::Step {
                id: NodeId(2),
                content: step.clone(),
            },
        ]),
        Err(ContextError::UnknownInvocation {
            invocation: inv(INV_1),
        }),
        "Op 引用后续 Step 的 InvocationId 必须报 UnknownInvocation"
    );

    let base = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: step.clone(),
        },
        PathRecord::Op {
            id: NodeId(3),
            op: &op_3,
        },
    ])
    .expect("基线路径应归约成功");
    let base_before = base.clone();

    // 1) UnknownNode / UnknownInvocation
    assert_eq!(
        base.validate_op(
            &ContextOp::new(ch("cli"), vec![ContextEdit::omit_node(NodeId(0))]).unwrap()
        ),
        Err(ContextError::UnknownNode { node: NodeId(0) })
    );
    assert_eq!(
        base.validate_op(
            &ContextOp::new(ch("cli"), vec![ContextEdit::omit_invocation(inv(INV_3))]).unwrap()
        ),
        Err(ContextError::UnknownInvocation {
            invocation: inv(INV_3),
        })
    );

    // 2) NodeKindMismatch：Op 拒绝一切编辑；Input/Step 跨类型编辑拒绝
    for edit in [
        ContextEdit::omit_node(NodeId(3)),
        ContextEdit::replace_input(NodeId(3), vec![text_sem("x")]).unwrap(),
        ContextEdit::replace_step(NodeId(3), "x").unwrap(),
        ContextEdit::strip_reasoning(NodeId(3)),
        ContextEdit::replace_image(NodeId(3), img_a, None).unwrap(),
    ] {
        assert_eq!(
            base.validate_op(&ContextOp::new(ch("cli"), vec![edit]).unwrap()),
            Err(ContextError::NodeKindMismatch {
                node: NodeId(3),
                actual: PathNodeKind::Op,
            }),
            "前置 Op 节点必须拒绝一切编辑"
        );
    }
    assert_eq!(
        base.validate_op(
            &ContextOp::new(
                ch("cli"),
                vec![ContextEdit::replace_step(NodeId(1), "x").unwrap()]
            )
            .unwrap()
        ),
        Err(ContextError::NodeKindMismatch {
            node: NodeId(1),
            actual: PathNodeKind::Input,
        })
    );
    assert_eq!(
        base.validate_op(
            &ContextOp::new(ch("cli"), vec![ContextEdit::strip_reasoning(NodeId(1))]).unwrap()
        ),
        Err(ContextError::NodeKindMismatch {
            node: NodeId(1),
            actual: PathNodeKind::Input,
        })
    );
    assert_eq!(
        base.validate_op(
            &ContextOp::new(
                ch("cli"),
                vec![ContextEdit::replace_input(NodeId(2), vec![text_sem("x")]).unwrap()],
            )
            .unwrap()
        ),
        Err(ContextError::NodeKindMismatch {
            node: NodeId(2),
            actual: PathNodeKind::Step,
        })
    );
    assert_eq!(
        base.validate_op(
            &ContextOp::new(
                ch("cli"),
                vec![ContextEdit::replace_image(NodeId(2), img_a, None).unwrap()],
            )
            .unwrap()
        ),
        Err(ContextError::NodeKindMismatch {
            node: NodeId(2),
            actual: PathNodeKind::Step,
        })
    );

    // 3) NodeAlreadyOmitted 优先于 Step 局部状态：先 OmitInvocation 再 OmitNode，后续再操作该调用报 NodeAlreadyOmitted
    let omit_then_touch_inv = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::omit_node(NodeId(2)),
            ContextEdit::replace_tool_result(inv(INV_1), "晚了").unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&omit_then_touch_inv),
        Err(ContextError::NodeAlreadyOmitted { node: NodeId(2) })
    );

    // 3) StepAlreadyReplaced 优先于 InvocationAlreadyOmitted；同时 Replaced Step 允许再次 ReplaceStep 与 OmitNode
    let replace_then_touch_omitted_inv = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::replace_step(NodeId(2), "第一版总结").unwrap(),
            ContextEdit::replace_step(NodeId(2), "第二版总结").unwrap(),
            ContextEdit::omit_invocation(inv(INV_1)),
        ],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&replace_then_touch_omitted_inv),
        Err(ContextError::StepAlreadyReplaced { node: NodeId(2) })
    );

    let replace_then_strip = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_step(NodeId(2), "总结").unwrap(),
            ContextEdit::strip_reasoning(NodeId(2)),
        ],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&replace_then_strip),
        Err(ContextError::StepAlreadyReplaced { node: NodeId(2) })
    );

    let replace_then_omit = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_step(NodeId(2), "总结").unwrap(),
            ContextEdit::omit_node(NodeId(2)),
        ],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&replace_then_omit),
        Ok(()),
        "已 ReplaceStep 的节点允许再执行 OmitNode"
    );

    // 4) 局部元素状态：InvocationAlreadyOmitted 与 ImageNotFound
    let double_omit_inv = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::replace_tool_result(inv(INV_1), "x").unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&double_omit_inv),
        Err(ContextError::InvocationAlreadyOmitted {
            invocation: inv(INV_1),
        })
    );

    let missing_img = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_image(NodeId(1), img_b, None).unwrap()],
    )
    .unwrap();
    assert_eq!(
        base.validate_op(&missing_img),
        Err(ContextError::ImageNotFound {
            node: NodeId(1),
            image: img_b,
        })
    );

    // 同批 ContextOp 顺序叠加：ReplaceInput 引入 img_b 后紧接着 ReplaceImage(img_b) 合法
    let chained_input_edit = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_input(NodeId(1), vec![image_sem(img_b)]).unwrap(),
            ContextEdit::replace_image(NodeId(1), img_b, Some("图已替换".to_owned())).unwrap(),
        ],
    )
    .unwrap();
    assert_eq!(base.validate_op(&chained_input_edit), Ok(()));

    // validate_op 全程只读无副作用
    assert_eq!(
        base, base_before,
        "validate_op 不得修改 EffectiveContext 状态"
    );
}

#[test]
fn resolve_step_local_edits_always_sanitize_signatures_and_preserve_unedited_steps() {
    let call_1 = bound_call(inv(INV_1), "read_file", 1, json!({"path": "a.rs"}));
    let call_2 = bound_call(inv(INV_2), "list_dir", 3, json!({"path": "."}));

    // Step 1 未经编辑，必须完整保留 provider_origin、逐片段 replay_state 与空文本签名载体
    let untouched_step = step_with_parts(
        Some(sample_origin()),
        vec![
            MessagePart {
                semantic: text_sem(""),
                replay_state: Some(OpaqueProviderState::new("thought-sig-keep").unwrap()),
            },
            reasoning_part("保留推理", Some("reason-sig-keep")),
            text_part("保留正文"),
        ],
        vec![],
    );

    // Step 2 原本不含 Reasoning，对其执行 StripReasoning 仍须清除签名、空文本载体并记入 operated_nodes
    let no_reasoning_step = step_with_parts(
        Some(sample_origin()),
        vec![
            MessagePart {
                semantic: text_sem("甲"),
                replay_state: Some(OpaqueProviderState::new("t-sig-1").unwrap()),
            },
            MessagePart {
                semantic: text_sem(""),
                replay_state: Some(OpaqueProviderState::new("empty-carrier").unwrap()),
            },
            MessagePart {
                semantic: text_sem("乙"),
                replay_state: Some(OpaqueProviderState::new("t-sig-2").unwrap()),
            },
        ],
        vec![],
    );

    // Step 3 测试 OmitInvocation（成对删除）与 ReplaceToolResult（canonical_json + digest），并随清除 provider_origin 一并剥离无来源 Reasoning
    let tool_step = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("思一", Some("r1")),
            MessagePart {
                semantic: MessageSemantic::ToolCall { call: call_1 },
                replay_state: Some(OpaqueProviderState::new("c1-sig").unwrap()),
            },
            reasoning_part("思二", Some("r2")),
            MessagePart {
                semantic: MessageSemantic::ToolCall {
                    call: call_2.clone(),
                },
                replay_state: Some(OpaqueProviderState::new("c2-sig").unwrap()),
            },
            MessagePart {
                semantic: text_sem(""),
                replay_state: Some(OpaqueProviderState::new("empty-tail").unwrap()),
            },
        ],
        vec![
            json_result(inv(INV_1), "read_file", json!("big")),
            StoredToolResult {
                invocation_id: inv(INV_2),
                name: "list_dir".to_owned(),
                payload: ResultPayload::Succeeded(SuccessContent::OutputTooLarge {
                    digest: [0x22; 32],
                    byte_length: 90_000,
                }),
            },
        ],
    );

    // Step 4 仅含 Reasoning + 空文本签名载体，StripReasoning 后变空并自动跳过（SkippedEmpty）
    let reasoning_only_step = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("仅推理", Some("r-only")),
            MessagePart {
                semantic: text_sem(""),
                replay_state: Some(OpaqueProviderState::new("carrier-only").unwrap()),
            },
        ],
        vec![],
    );

    // 先编辑后面的 NodeId(4)，再编辑前面的 NodeId(2)，验证 operated_nodes 按路径出现顺序输出
    let op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::strip_reasoning(NodeId(4)),
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::replace_tool_result(inv(INV_2), "精简列表").unwrap(),
            ContextEdit::strip_reasoning(NodeId(2)),
        ],
    )
    .unwrap();

    let ctx = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: untouched_step.clone(),
        },
        PathRecord::Step {
            id: NodeId(2),
            content: no_reasoning_step,
        },
        PathRecord::Step {
            id: NodeId(3),
            content: tool_step,
        },
        PathRecord::Step {
            id: NodeId(4),
            content: reasoning_only_step,
        },
        PathRecord::Op {
            id: NodeId(5),
            op: &op,
        },
    ])
    .expect("归约应成功");

    let inspection = ctx.inspect();
    assert_eq!(
        inspection.operated_nodes,
        vec![
            OperatedNode {
                node: NodeId(2),
                status: NodeStatus::Modified,
            },
            OperatedNode {
                node: NodeId(3),
                status: NodeStatus::Modified,
            },
            OperatedNode {
                node: NodeId(4),
                status: NodeStatus::SkippedEmpty,
            },
        ],
        "operated_nodes 必须按路径顺序输出，且无 Reasoning 的 Step 经 StripReasoning 后也必须进入"
    );

    let projected = ctx.project();
    assert_eq!(
        projected.len(),
        3,
        "Step 4 清空后应被跳过，仅保留 Step 1/2/3"
    );

    // Step 1 原样保留
    assert_eq!(projected[0], ConversationItem::Step(untouched_step));

    // Step 2：剥离 origin/replay_state，剔除空文本并合并相邻 Text("甲") + Text("乙") -> Text("甲乙")
    assert_eq!(
        projected[1],
        ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(MessageRole::Assistant, None, vec![text_part("甲乙")]),
            results: vec![],
        })
    );

    // Step 3：INV_1 成对移出，INV_2 载荷替换为规范 JSON 字符串与摘要，provider_origin/replay_state 清零并同步剥离无来源 Reasoning
    let expected_val = Value::String("精简列表".to_owned());
    let expected_canonical = canonical_json(&expected_val);
    assert_eq!(
        projected[2],
        ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(
                MessageRole::Assistant,
                None,
                vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
                    call: call_2,
                })],
            ),
            results: vec![StoredToolResult {
                invocation_id: inv(INV_2),
                name: "list_dir".to_owned(),
                payload: ResultPayload::Succeeded(SuccessContent::Json {
                    value: expected_val,
                    digest: tool_content_digest(&expected_canonical),
                    byte_length: expected_canonical.len() as u64,
                }),
            }],
        })
    );
    assert_eq!(
        inspection.entries,
        vec![
            EffectiveEntrySummary::Step {
                node: NodeId(1),
                text_bytes: "保留正文".len(),
                reasoning_bytes: "保留推理".len(),
                tool_call_count: 0,
                tool_result_bytes: 0,
            },
            EffectiveEntrySummary::Step {
                node: NodeId(2),
                text_bytes: "甲乙".len(),
                reasoning_bytes: 0,
                tool_call_count: 0,
                tool_result_bytes: 0,
            },
            EffectiveEntrySummary::Step {
                node: NodeId(3),
                text_bytes: 0,
                reasoning_bytes: 0,
                tool_call_count: 1,
                tool_result_bytes: expected_canonical.len(),
            },
        ],
        "未编辑 Step 1 保留 reasoning_bytes，经局部编辑的 Step 3 同步剥离无来源 Reasoning 后 reasoning_bytes 必须为 0"
    );

    // 补充验证：OmitInvocation 移出唯一工具调用导致 Step 清空（SkippedEmpty），随后 ReplaceStep 恢复为纯助手结论，以及 OmitInvocation 合并两侧 Text
    let call_a = bound_call(inv(INV_1), "read_file", 1, json!({"path": "a.rs"}));
    let call_b = bound_call(inv(INV_2), "list_dir", 0, json!({"path": "."}));
    let text_call_text = step_with_parts(
        Some(sample_origin()),
        vec![
            text_part("前"),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_a }),
            text_part("后"),
        ],
        vec![json_result(inv(INV_1), "read_file", json!("x"))],
    );
    let call_only = step_with_parts(
        Some(sample_origin()),
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_b,
        })],
        vec![json_result(inv(INV_2), "list_dir", json!("y"))],
    );
    let op_omit_calls = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::omit_invocation(inv(INV_2)),
        ],
    )
    .unwrap();
    let ctx_mid = resolve(&[
        PathRecord::Step {
            id: NodeId(10),
            content: text_call_text.clone(),
        },
        PathRecord::Step {
            id: NodeId(11),
            content: call_only.clone(),
        },
        PathRecord::Op {
            id: NodeId(12),
            op: &op_omit_calls,
        },
    ])
    .expect("成对移出调用归约应成功");
    assert_eq!(
        ctx_mid.inspect().operated_nodes,
        vec![
            OperatedNode {
                node: NodeId(10),
                status: NodeStatus::Modified,
            },
            OperatedNode {
                node: NodeId(11),
                status: NodeStatus::SkippedEmpty,
            },
        ]
    );
    assert_eq!(
        ctx_mid.project(),
        vec![ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(MessageRole::Assistant, None, vec![text_part("前后")]),
            results: vec![],
        })],
        "OmitInvocation 移出中间 ToolCall 后两侧文本应合并，纯调用 Step 清空后应跳过"
    );

    let op_replace = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_step(NodeId(11), "已归并结论").unwrap()],
    )
    .unwrap();
    let ctx_replaced = resolve(&[
        PathRecord::Step {
            id: NodeId(10),
            content: text_call_text,
        },
        PathRecord::Step {
            id: NodeId(11),
            content: call_only,
        },
        PathRecord::Op {
            id: NodeId(12),
            op: &op_omit_calls,
        },
        PathRecord::Op {
            id: NodeId(13),
            op: &op_replace,
        },
    ])
    .expect("ReplaceStep 恢复 SkippedEmpty Step 应成功");
    assert_eq!(
        ctx_replaced.project()[1],
        ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(
                MessageRole::Assistant,
                None,
                vec![text_part("已归并结论")],
            ),
            results: vec![],
        })
    );
}

#[test]
fn replace_tool_result_preserves_failed_outcome_and_rejects_non_replaceable_outcomes() {
    let inv_failed = inv("11111111-1111-4111-8111-111111111111");
    let inv_not_exec = inv("22222222-2222-4222-8222-222222222222");
    let inv_no_result = inv("33333333-3333-4333-8333-333333333333");
    let inv_cancelled = inv("44444444-4444-4444-8444-444444444444");
    let inv_reported = inv("55555555-5555-4555-8555-555555555555");
    let inv_succeeded = inv("66666666-6666-4666-8666-666666666666");

    let call_failed = bound_call(inv_failed, "read_file", 0, json!({"path": "/secret"}));
    let call_not_exec = bound_call(inv_not_exec, "t_ne", 1, json!({}));
    let call_no_result = bound_call(inv_no_result, "t_nr", 2, json!({}));
    let call_cancelled = bound_call(inv_cancelled, "t_ca", 3, json!({}));
    let call_reported = bound_call(inv_reported, "t_rp", 4, json!({}));
    let call_succeeded = bound_call(inv_succeeded, "t_ok", 5, json!({}));

    let step = step_with_parts(
        Some(sample_origin()),
        vec![
            MessagePart {
                semantic: MessageSemantic::ToolCall {
                    call: call_failed.clone(),
                },
                replay_state: Some(OpaqueProviderState::new("sig-fail").unwrap()),
            },
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_not_exec.clone(),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_no_result.clone(),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_cancelled.clone(),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_reported.clone(),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: call_succeeded.clone(),
            }),
        ],
        vec![
            StoredToolResult {
                invocation_id: inv_failed,
                name: "read_file".to_owned(),
                payload: ResultPayload::Failed(ToolError {
                    code: "permission_denied".to_owned(),
                    message: "原始过长失败堆栈详情".to_owned(),
                }),
            },
            StoredToolResult {
                invocation_id: inv_not_exec,
                name: "t_ne".to_owned(),
                payload: ResultPayload::NotExecuted,
            },
            StoredToolResult {
                invocation_id: inv_no_result,
                name: "t_nr".to_owned(),
                payload: ResultPayload::Indeterminate(IndeterminateCause::NoResult),
            },
            StoredToolResult {
                invocation_id: inv_cancelled,
                name: "t_ca".to_owned(),
                payload: ResultPayload::Indeterminate(IndeterminateCause::Cancelled),
            },
            StoredToolResult {
                invocation_id: inv_reported,
                name: "t_rp".to_owned(),
                payload: ResultPayload::Indeterminate(IndeterminateCause::Reported),
            },
            json_result(inv_succeeded, "t_ok", json!("ok")),
        ],
    );

    let base = resolve(&[PathRecord::Step {
        id: NodeId(1),
        content: step.clone(),
    }])
    .expect("基线 Step 应归约成功");
    let base_before = base.clone();

    // NotExecuted 与三种 Indeterminate 在 validate_op() 与 resolve() 中均必须拒绝，且 validate_op 无副作用
    for (target_inv, expected_outcome) in [
        (inv_not_exec, ToolResultOutcome::NotExecuted),
        (inv_no_result, ToolResultOutcome::Indeterminate),
        (inv_cancelled, ToolResultOutcome::Indeterminate),
        (inv_reported, ToolResultOutcome::Indeterminate),
    ] {
        let bad_op = ContextOp::new(
            ch("cli"),
            vec![
                // 前置合法编辑后接非法 ReplaceToolResult，验证失败时 validate_op 不污染原状态
                ContextEdit::replace_tool_result(inv_failed, "先改失败消息").unwrap(),
                ContextEdit::replace_tool_result(target_inv, "不可篡改为成功").unwrap(),
            ],
        )
        .unwrap();
        let expected_err = ContextError::ToolResultNotReplaceable {
            invocation: target_inv,
            outcome: expected_outcome,
        };
        assert_eq!(
            base.validate_op(&bad_op),
            Err(expected_err.clone()),
            "validate_op 必须拒绝替换 {expected_outcome:?} 结局的工具结果"
        );
        assert_eq!(
            resolve(&[
                PathRecord::Step {
                    id: NodeId(1),
                    content: step.clone(),
                },
                PathRecord::Op {
                    id: NodeId(2),
                    op: &bad_op,
                },
            ]),
            Err(expected_err),
            "resolve 必须拒绝替换 {expected_outcome:?} 结局的工具结果"
        );
    }
    assert_eq!(
        base, base_before,
        "validate_op 拒绝后不得污染原 EffectiveContext"
    );

    // Failed 与 Succeeded 共享 MAX_TOOL_CONTENT_BYTES（65,536 规范 JSON 字符串）单一标尺，
    // 16 KiB 与贴近 65,536 上限的 Failed 替换消息均直接通过且零截断，inspect() 与 project() 精确一致
    let other_results_bytes = canonical_json(&json!({"outcome": "not_executed"})).len()
        + canonical_json(&json!({"outcome": "indeterminate", "cause": "no_result"})).len()
        + canonical_json(&json!({"outcome": "indeterminate", "cause": "cancelled"})).len()
        + canonical_json(&json!({"outcome": "indeterminate", "cause": "reported"})).len()
        + canonical_json(&json!("ok")).len();

    for (label, replacement) in [
        ("16 KiB 失败说明", "e".repeat(16_384)),
        ("贴近上限的多字节中文失败说明", "界".repeat(21_844)),
        (
            "恰好 65,536 规范 JSON 的 ASCII 失败说明",
            "e".repeat(MAX_TOOL_CONTENT_BYTES - 2),
        ),
    ] {
        let op_long_failed = ContextOp::new(
            ch("cli"),
            vec![ContextEdit::replace_tool_result(inv_failed, replacement.clone()).unwrap()],
        )
        .unwrap();
        assert_eq!(
            base.validate_op(&op_long_failed),
            Ok(()),
            "validate_op 应接受 {label}"
        );
        let ctx_long_failed = resolve(&[
            PathRecord::Step {
                id: NodeId(1),
                content: step.clone(),
            },
            PathRecord::Op {
                id: NodeId(2),
                op: &op_long_failed,
            },
        ])
        .expect("Failed 长替换消息应零截断通过");

        let ConversationItem::Step(ref step_long) = ctx_long_failed.project()[0] else {
            panic!("首项应为 Step");
        };
        assert_eq!(
            step_long.results[0].payload,
            ResultPayload::Failed(ToolError {
                code: "permission_denied".to_owned(),
                message: replacement.clone(),
            }),
            "{label} 必须保留 Failed 结局与原错误码且零截断"
        );
        let expected_failed_bytes = canonical_json(&json!({
            "error": { "code": "permission_denied", "message": replacement }
        }))
        .len();
        assert_eq!(
            ctx_long_failed.inspect().entries,
            vec![EffectiveEntrySummary::Step {
                node: NodeId(1),
                text_bytes: 0,
                reasoning_bytes: 0,
                tool_call_count: 6,
                tool_result_bytes: expected_failed_bytes + other_results_bytes,
            }],
            "{label} 在 inspect() 中的字节统计必须与零截断 Failed 投影完全一致"
        );
    }

    // Failed 结局允许替换：保留 Failed、原 code 与 assistant 同源回放状态；支持再次替换与后续 OmitInvocation
    let op_replace_failed_1 = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_tool_result(inv_failed, "精简失败原因").unwrap()],
    )
    .unwrap();
    let ctx_failed_1 = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_failed_1,
        },
    ])
    .expect("替换 Failed 结果应成功");

    let ConversationItem::Step(ref step_after_1) = ctx_failed_1.project()[0] else {
        panic!("首项应为 Step");
    };
    assert_eq!(
        step_after_1.assistant, step.assistant,
        "单独执行 ReplaceToolResult 必须原样保留 assistant 的 provider_origin 与逐片段 replay_state"
    );
    assert_eq!(
        step_after_1.results[0],
        StoredToolResult {
            invocation_id: inv_failed,
            name: "read_file".to_owned(),
            payload: ResultPayload::Failed(ToolError {
                code: "permission_denied".to_owned(),
                message: "精简失败原因".to_owned(),
            }),
        },
        "ReplaceToolResult 作用于 Failed 必须保留 Failed 结局与原机器错误码"
    );

    // 同一活跃 Failed 调用支持再次 ReplaceToolResult，且继续保留 assistant 同源回放状态，并可后续 OmitInvocation
    let op_replace_again = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_tool_result(inv_failed, "二版失败说明").unwrap()],
    )
    .unwrap();
    let ctx_failed_2 = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_failed_1,
        },
        PathRecord::Op {
            id: NodeId(3),
            op: &op_replace_again,
        },
    ])
    .expect("对同一 Failed 调用再次 ReplaceToolResult 应成功");
    let ConversationItem::Step(ref step_after_2) = ctx_failed_2.project()[0] else {
        panic!("首项应为 Step");
    };
    assert_eq!(
        step_after_2.assistant, step.assistant,
        "再次执行 ReplaceToolResult 仍须原样保留 assistant 的 provider_origin 与逐片段 replay_state"
    );
    assert_eq!(
        step_after_2.results[0].payload,
        ResultPayload::Failed(ToolError {
            code: "permission_denied".to_owned(),
            message: "二版失败说明".to_owned(),
        })
    );

    let op_omit_failed =
        ContextOp::new(ch("cli"), vec![ContextEdit::omit_invocation(inv_failed)]).unwrap();
    let ctx_after_omit = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: step,
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_failed_1,
        },
        PathRecord::Op {
            id: NodeId(3),
            op: &op_replace_again,
        },
        PathRecord::Op {
            id: NodeId(4),
            op: &op_omit_failed,
        },
    ])
    .expect("替换 Failed 后继续 OmitInvocation 应成功");
    let ConversationItem::Step(ref step_after_omit) = ctx_after_omit.project()[0] else {
        panic!("首项应为 Step");
    };
    assert_eq!(
        step_after_omit.assistant.provider_origin, None,
        "叠加 OmitInvocation 修改助手消息后必须清除 provider_origin"
    );
    assert!(
        step_after_omit
            .assistant
            .parts
            .iter()
            .all(|part| part.replay_state.is_none()),
        "叠加 OmitInvocation 修改助手消息后必须清除剩余片段的 replay_state"
    );
    assert_eq!(
        step_after_omit.results.len(),
        5,
        "OmitInvocation 应成对移出该 Failed 调用与结果"
    );
    assert!(
        step_after_omit
            .results
            .iter()
            .all(|result| result.invocation_id != inv_failed)
    );
}

#[test]
fn replace_tool_result_preserves_assistant_signatures_and_commutes_with_assistant_edits() {
    let call_1 = bound_call(inv(INV_1), "read_file", 1, json!({"path": "a.rs"}));
    let call_2 = bound_call(inv(INV_2), "write_file", 2, json!({"path": "b.rs"}));

    // 模拟 Gemini 3 GenerateContent 当前轮 Step：
    // 携带 provider_origin、Reasoning + thoughtSignature、两个 ToolCall + thoughtSignature、空文本签名载体
    let gemini_step = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("思考", Some("thought-sig-reasoning")),
            MessagePart {
                semantic: MessageSemantic::ToolCall {
                    call: call_1.clone(),
                },
                replay_state: Some(OpaqueProviderState::new("thought-sig-call-1").unwrap()),
            },
            MessagePart {
                semantic: MessageSemantic::ToolCall {
                    call: call_2.clone(),
                },
                replay_state: Some(OpaqueProviderState::new("thought-sig-call-2").unwrap()),
            },
            MessagePart {
                semantic: text_sem(""),
                replay_state: Some(OpaqueProviderState::new("thought-sig-empty-text").unwrap()),
            },
        ],
        vec![
            json_result(inv(INV_1), "read_file", json!("超长文件内容")),
            StoredToolResult {
                invocation_id: inv(INV_2),
                name: "write_file".to_owned(),
                payload: ResultPayload::Failed(ToolError {
                    code: "permission_denied".to_owned(),
                    message: "原始拒绝详情".to_owned(),
                }),
            },
        ],
    );

    // 1) 单独执行 ReplaceToolResult（同时覆盖 Succeeded 与 Failed）：assistant 逐字节保留
    let op_replace_both = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_tool_result(inv(INV_1), "精简文件摘要").unwrap(),
            ContextEdit::replace_tool_result(inv(INV_2), "精简拒绝原因").unwrap(),
        ],
    )
    .unwrap();
    let ctx_replaced = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: gemini_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_both,
        },
    ])
    .expect("单独替换两条工具结果应成功");

    let expected_ok_val = Value::String("精简文件摘要".to_owned());
    let expected_ok_canonical = canonical_json(&expected_ok_val);
    let expected_failed_canonical = canonical_json(&json!({
        "error": { "code": "permission_denied", "message": "精简拒绝原因" }
    }));

    assert_eq!(
        ctx_replaced.project(),
        vec![ConversationItem::Step(StepContent {
            assistant: gemini_step.assistant.clone(),
            results: vec![
                StoredToolResult {
                    invocation_id: inv(INV_1),
                    name: "read_file".to_owned(),
                    payload: ResultPayload::Succeeded(SuccessContent::Json {
                        value: expected_ok_val.clone(),
                        digest: tool_content_digest(&expected_ok_canonical),
                        byte_length: expected_ok_canonical.len() as u64,
                    }),
                },
                StoredToolResult {
                    invocation_id: inv(INV_2),
                    name: "write_file".to_owned(),
                    payload: ResultPayload::Failed(ToolError {
                        code: "permission_denied".to_owned(),
                        message: "精简拒绝原因".to_owned(),
                    }),
                },
            ],
        })],
        "单独 ReplaceToolResult 后 assistant 的 provider_origin、Reasoning、空签名载体与全部 thoughtSignature 必须逐字节保留"
    );

    let insp_replaced = ctx_replaced.inspect();
    assert_eq!(
        insp_replaced.operated_nodes,
        vec![OperatedNode {
            node: NodeId(1),
            status: NodeStatus::Modified,
        }]
    );
    assert_eq!(
        insp_replaced.entries,
        vec![EffectiveEntrySummary::Step {
            node: NodeId(1),
            text_bytes: 0,
            reasoning_bytes: "思考".len(),
            tool_call_count: 2,
            tool_result_bytes: expected_ok_canonical.len() + expected_failed_canonical.len(),
        }],
        "单独 ReplaceToolResult 后 inspect() 必须保留原 reasoning_bytes 并反映更新后的 tool_result_bytes"
    );

    // 2a) 与 StripReasoning 叠加且满足正反顺序交换律
    let op_replace_then_strip = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_tool_result(inv(INV_1), "精简文件摘要").unwrap(),
            ContextEdit::strip_reasoning(NodeId(1)),
        ],
    )
    .unwrap();
    let op_strip_then_replace = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::strip_reasoning(NodeId(1)),
            ContextEdit::replace_tool_result(inv(INV_1), "精简文件摘要").unwrap(),
        ],
    )
    .unwrap();
    let ctx_rs = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: gemini_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_then_strip,
        },
    ])
    .expect("[ReplaceToolResult, StripReasoning] 应归约成功");
    let ctx_sr = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: gemini_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_strip_then_replace,
        },
    ])
    .expect("[StripReasoning, ReplaceToolResult] 应归约成功");

    assert_eq!(
        ctx_rs, ctx_sr,
        "ReplaceToolResult 与 StripReasoning 正反顺序归约出的 EffectiveContext 必须完全相等"
    );
    assert_eq!(ctx_rs.inspect(), ctx_sr.inspect());
    assert_eq!(ctx_rs.project(), ctx_sr.project());
    assert_eq!(
        ctx_rs.project(),
        vec![ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(
                MessageRole::Assistant,
                None,
                vec![
                    MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_1 }),
                    MessagePart::semantic_only(MessageSemantic::ToolCall {
                        call: call_2.clone(),
                    }),
                ],
            ),
            results: vec![
                StoredToolResult {
                    invocation_id: inv(INV_1),
                    name: "read_file".to_owned(),
                    payload: ResultPayload::Succeeded(SuccessContent::Json {
                        value: expected_ok_val,
                        digest: tool_content_digest(&expected_ok_canonical),
                        byte_length: expected_ok_canonical.len() as u64,
                    }),
                },
                StoredToolResult {
                    invocation_id: inv(INV_2),
                    name: "write_file".to_owned(),
                    payload: ResultPayload::Failed(ToolError {
                        code: "permission_denied".to_owned(),
                        message: "原始拒绝详情".to_owned(),
                    }),
                },
            ],
        })],
        "叠加 StripReasoning 后必须清除 provider_origin 与全部 replay_state、剥离 Reasoning 与空文本载体"
    );

    // 2b) 与 OmitInvocation 叠加且满足正反顺序交换律
    let op_replace_then_omit = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_tool_result(inv(INV_2), "精简拒绝原因").unwrap(),
            ContextEdit::omit_invocation(inv(INV_1)),
        ],
    )
    .unwrap();
    let op_omit_then_replace = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::replace_tool_result(inv(INV_2), "精简拒绝原因").unwrap(),
        ],
    )
    .unwrap();
    let ctx_ro = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: gemini_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_replace_then_omit,
        },
    ])
    .expect("[ReplaceToolResult(inv2), OmitInvocation(inv1)] 应归约成功");
    let ctx_or = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: gemini_step,
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &op_omit_then_replace,
        },
    ])
    .expect("[OmitInvocation(inv1), ReplaceToolResult(inv2)] 应归约成功");

    assert_eq!(
        ctx_ro, ctx_or,
        "ReplaceToolResult(inv2) 与 OmitInvocation(inv1) 正反顺序归约出的 EffectiveContext 必须完全相等"
    );
    assert_eq!(ctx_ro.inspect(), ctx_or.inspect());
    assert_eq!(ctx_ro.project(), ctx_or.project());
    assert_eq!(
        ctx_ro.project(),
        vec![ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(
                MessageRole::Assistant,
                None,
                vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
                    call: call_2,
                })],
            ),
            results: vec![StoredToolResult {
                invocation_id: inv(INV_2),
                name: "write_file".to_owned(),
                payload: ResultPayload::Failed(ToolError {
                    code: "permission_denied".to_owned(),
                    message: "精简拒绝原因".to_owned(),
                }),
            }],
        })],
        "叠加 OmitInvocation 后必须成对移出 inv1、保留替换后的 inv2，并清除签名与无来源 Reasoning/空文本载体"
    );
}

#[test]
fn step_local_edit_strips_all_unanchored_reasoning_and_skips_empty_steps() {
    let call_1 = bound_call(inv(INV_1), "read_file", 1, json!({"path": "a.rs"}));
    let call_2 = bound_call(inv(INV_2), "list_dir", 1, json!({"path": "."}));
    let call_3 = bound_call(inv(INV_3), "stat_file", 4, json!({"path": "b.rs"}));

    // Step 1：仅含 Anthropic redacted_thinking（空 Reasoning + replay_state）与唯一 ToolCall
    let redacted_only_step = step_with_parts(
        Some(ReplayOrigin {
            protocol: Protocol::Messages,
            provider_id: ProviderId::parse("anthropic").unwrap(),
        }),
        vec![
            reasoning_part("", Some("redacted:opaque-block-1")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_1 }),
        ],
        vec![json_result(inv(INV_1), "read_file", json!("ok"))],
    );

    // Step 2：仅含普通非空 thinking（Reasoning）与唯一 ToolCall
    let thinking_only_step = step_with_parts(
        Some(ReplayOrigin {
            protocol: Protocol::Messages,
            provider_id: ProviderId::parse("anthropic").unwrap(),
        }),
        vec![
            reasoning_part("普通思考过程", Some("think-sig-1")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_2 }),
        ],
        vec![json_result(inv(INV_2), "list_dir", json!([]))],
    );

    // Step 3：非空 Reasoning 与空 redacted_thinking 夹在两段 Text 中间，外加 ToolCall
    let mixed_step = step_with_parts(
        Some(ReplayOrigin {
            protocol: Protocol::Messages,
            provider_id: ProviderId::parse("anthropic").unwrap(),
        }),
        vec![
            text_part("前半"),
            reasoning_part("中间思考", Some("think-sig-2")),
            reasoning_part("", Some("redacted:opaque-block-2")),
            text_part("后半"),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_3 }),
        ],
        vec![json_result(inv(INV_3), "stat_file", json!({"size": 1}))],
    );

    let op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(inv(INV_1)),
            ContextEdit::omit_invocation(inv(INV_2)),
            ContextEdit::omit_invocation(inv(INV_3)),
        ],
    )
    .unwrap();

    let ctx = resolve(&[
        PathRecord::Step {
            id: NodeId(1),
            content: redacted_only_step,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: thinking_only_step,
        },
        PathRecord::Step {
            id: NodeId(3),
            content: mixed_step,
        },
        PathRecord::Op {
            id: NodeId(4),
            op: &op,
        },
    ])
    .expect("局部编辑归约应成功");

    let inspection = ctx.inspect();
    assert_eq!(
        inspection.operated_nodes,
        vec![
            OperatedNode {
                node: NodeId(1),
                status: NodeStatus::SkippedEmpty,
            },
            OperatedNode {
                node: NodeId(2),
                status: NodeStatus::SkippedEmpty,
            },
            OperatedNode {
                node: NodeId(3),
                status: NodeStatus::Modified,
            },
        ],
        "移出唯一调用后仅剩空 redacted_thinking 或普通非空 thinking 的 Step 均必须进入 SkippedEmpty"
    );
    assert_eq!(
        inspection.entries,
        vec![EffectiveEntrySummary::Step {
            node: NodeId(3),
            text_bytes: "前半后半".len(),
            reasoning_bytes: 0,
            tool_call_count: 0,
            tool_result_bytes: 0,
        }],
        "Step 1/2 清空后均不得出现在 inspect().entries 中，Step 3 剥离无来源 Reasoning 后 reasoning_bytes 必须为 0"
    );
    assert_eq!(
        ctx.project(),
        vec![ConversationItem::Step(StepContent {
            assistant: NativeMessage::new(
                MessageRole::Assistant,
                None,
                vec![text_part("前半后半")]
            ),
            results: vec![],
        })],
        "Step 1/2 应跳过；Step 3 应剥离全部无来源 Reasoning 并将两侧 Text 合并"
    );
}

#[test]
fn resolve_replace_image_merges_text_skips_empty_and_recovers_on_replace_input() {
    let img_a = img(1, 100);
    let img_b = img(2, 250);

    // Input 1 含重复图片 img_a 与其他图片 img_b：ReplaceImage(img_a, Some) 替换全部匹配项并合并相邻文本
    let input_1 = ContextInput::new(
        ch("screenshot"),
        vec![
            text_sem("前"),
            image_sem(img_a),
            image_sem(img_a),
            text_sem("中"),
            image_sem(img_b),
            text_sem("后"),
        ],
    )
    .unwrap();

    // Input 2 仅含 img_a：先 ReplaceImage(None) 清空为 SkippedEmpty，再 ReplaceInput 恢复为有效输入
    let input_2 = ContextInput::new(ch("doc:spec.md"), vec![image_sem(img_a)]).unwrap();

    let op_clear = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_image(NodeId(1), img_a, Some("[略]".to_owned())).unwrap(),
            ContextEdit::replace_image(NodeId(2), img_a, None).unwrap(),
        ],
    )
    .unwrap();

    let ctx_cleared = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input_1,
        },
        PathRecord::Input {
            id: NodeId(2),
            input: &input_2,
        },
        PathRecord::Op {
            id: NodeId(3),
            op: &op_clear,
        },
    ])
    .expect("清空前归约应成功");

    let insp_cleared = ctx_cleared.inspect();
    assert_eq!(
        insp_cleared.entries.len(),
        1,
        "Input 2 清空后不应进入 entries"
    );
    assert_eq!(
        insp_cleared.operated_nodes,
        vec![
            OperatedNode {
                node: NodeId(1),
                status: NodeStatus::Modified,
            },
            OperatedNode {
                node: NodeId(2),
                status: NodeStatus::SkippedEmpty,
            },
        ]
    );
    assert_eq!(
        insp_cleared.channel_counts,
        BTreeMap::from([(ch("screenshot"), 1)]),
        "清空跳过的 Input 2 不应计入 channel_counts"
    );
    assert_eq!(insp_cleared.images, vec![img_b]);
    assert_eq!(insp_cleared.total_image_bytes, 250);

    // 验证 Input 1 的重复 img_a 均已替换且合并为 "前[略][略]中" + img_b + "后"
    assert_eq!(
        ctx_cleared.project(),
        vec![ConversationItem::Message(NativeMessage::new(
            MessageRole::User,
            None,
            vec![
                text_part("<lattice-context channel=\"screenshot\">\n前[略][略]中"),
                MessagePart::semantic_only(image_sem(img_b)),
                text_part("后\n</lattice-context>"),
            ],
        ))]
    );

    // 对处于 SkippedEmpty 的 Input 2 执行 ReplaceInput 可恢复为有效输入且保留原 Channel
    let op_recover = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_input(NodeId(2), vec![text_sem("已恢复")]).unwrap()],
    )
    .unwrap();
    let ctx_recovered = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input_1,
        },
        PathRecord::Input {
            id: NodeId(2),
            input: &input_2,
        },
        PathRecord::Op {
            id: NodeId(3),
            op: &op_clear,
        },
        PathRecord::Op {
            id: NodeId(4),
            op: &op_recover,
        },
    ])
    .expect("恢复归约应成功");

    let insp_recovered = ctx_recovered.inspect();
    assert_eq!(insp_recovered.entries.len(), 2);
    assert_eq!(
        insp_recovered.operated_nodes[1],
        OperatedNode {
            node: NodeId(2),
            status: NodeStatus::Modified,
        }
    );
    assert_eq!(
        insp_recovered.channel_counts,
        BTreeMap::from([(ch("doc:spec.md"), 1), (ch("screenshot"), 1)])
    );
    assert_eq!(
        ctx_recovered.project()[1],
        ConversationItem::Message(NativeMessage::new(
            MessageRole::User,
            None,
            vec![text_part(
                "<lattice-context channel=\"doc:spec.md\">\n已恢复\n</lattice-context>"
            )],
        ))
    );
}

// ============================================================================
// 4. inspect() 客观统计（覆盖全部 5 种 ResultPayload 变体与重复图片）
// ============================================================================

#[test]
fn inspect_computes_exact_objective_byte_stats_across_all_result_payloads() {
    // 空路径产出全零统计与空投影
    let empty = resolve(&[]).expect("空路径归约应成功");
    assert_eq!(
        empty.inspect(),
        ContextInspection {
            entries: vec![],
            operated_nodes: vec![],
            channel_counts: BTreeMap::new(),
            total_text_bytes: 0,
            images: vec![],
            total_image_bytes: 0,
        }
    );
    assert!(empty.project().is_empty());

    let img_a = img(1, 100);
    let img_b = img(2, 300);

    let input_1 = ContextInput::new(
        ch("tui"),
        vec![text_sem("你好"), image_sem(img_a), image_sem(img_a)],
    )
    .unwrap();
    let input_2 = ContextInput::new(ch("tui"), vec![image_sem(img_b)]).unwrap();
    let input_3 = ContextInput::new(ch("cli"), vec![text_sem("将被移出")]).unwrap();

    // 构造覆盖全部 5 种 ResultPayload 变体的 Step（其中两条历史 Failed 分别覆盖超 64 KiB 多字节中文与高转义换行裁剪边界）
    let inv_json = inv("11111111-1111-4111-8111-111111111111");
    let inv_large = inv("22222222-2222-4222-8222-222222222222");
    let inv_failed_cjk = inv("33333333-3333-4333-8333-333333333333");
    let inv_failed_escape = inv("66666666-6666-4666-8666-666666666666");
    let inv_not_exec = inv("44444444-4444-4444-8444-444444444444");
    let inv_indet = inv("55555555-5555-4555-8555-555555555555");

    let long_utf8_err = "中".repeat(22_000); // 66,000 字节；经 bound_tool_error_message 裁剪为 21,844 个 '中'（规范 JSON 65,534 字节）
    let truncated_cjk_err = "中".repeat(21_844);
    let long_escape_err = "\n".repeat(40_000); // 原文 40,000 字节、规范 JSON 80,002 字节；裁剪为 32,767 个 '\n'（规范 JSON 65,536 字节）
    let truncated_escape_err = "\n".repeat(32_767);

    let res_json = json_result(inv_json, "t1", json!({"k": "v"}));
    let digest_large = [0x0f; 32];
    let res_large = StoredToolResult {
        invocation_id: inv_large,
        name: "t2".to_owned(),
        payload: ResultPayload::Succeeded(SuccessContent::OutputTooLarge {
            digest: digest_large,
            byte_length: 70_000,
        }),
    };
    let res_failed_cjk = StoredToolResult {
        invocation_id: inv_failed_cjk,
        name: "t3".to_owned(),
        payload: ResultPayload::Failed(ToolError {
            code: "io_error".to_owned(),
            message: long_utf8_err,
        }),
    };
    let res_failed_escape = StoredToolResult {
        invocation_id: inv_failed_escape,
        name: "t6".to_owned(),
        payload: ResultPayload::Failed(ToolError {
            code: "escape_error".to_owned(),
            message: long_escape_err,
        }),
    };
    let res_not_exec = StoredToolResult {
        invocation_id: inv_not_exec,
        name: "t4".to_owned(),
        payload: ResultPayload::NotExecuted,
    };
    let res_indet = StoredToolResult {
        invocation_id: inv_indet,
        name: "t5".to_owned(),
        payload: ResultPayload::Indeterminate(IndeterminateCause::Cancelled),
    };

    let expected_json_bytes = canonical_json(&json!({"k": "v"})).len();
    let expected_large_bytes = canonical_json(&json!({
        "outcome": "succeeded",
        "content_unavailable": "output_too_large",
        "digest": "0f".repeat(32),
        "byte_length": 70_000u64,
    }))
    .len();
    let expected_failed_cjk_bytes = canonical_json(&json!({
        "error": { "code": "io_error", "message": truncated_cjk_err }
    }))
    .len();
    let expected_failed_escape_bytes = canonical_json(&json!({
        "error": { "code": "escape_error", "message": truncated_escape_err }
    }))
    .len();
    let expected_not_exec_bytes = canonical_json(&json!({"outcome": "not_executed"})).len();
    let expected_indet_bytes =
        canonical_json(&json!({"outcome": "indeterminate", "cause": "cancelled"})).len();
    let expected_tool_result_bytes = expected_json_bytes
        + expected_large_bytes
        + expected_failed_cjk_bytes
        + expected_failed_escape_bytes
        + expected_not_exec_bytes
        + expected_indet_bytes;

    let step = step_with_parts(
        None,
        vec![
            reasoning_part("推理", None),
            text_part("正文"),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_json, "t1", 2, json!({})),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_large, "t2", 3, json!({})),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_failed_cjk, "t3", 4, json!({})),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_failed_escape, "t6", 5, json!({})),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_not_exec, "t4", 6, json!({})),
            }),
            MessagePart::semantic_only(MessageSemantic::ToolCall {
                call: bound_call(inv_indet, "t5", 7, json!({})),
            }),
        ],
        vec![
            res_json,
            res_large,
            res_failed_cjk,
            res_failed_escape,
            res_not_exec,
            res_indet,
        ],
    );

    let op = ContextOp::new(ch("cli"), vec![ContextEdit::omit_node(NodeId(3))]).unwrap();

    let ctx = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input_1,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: step,
        },
        PathRecord::Input {
            id: NodeId(3),
            input: &input_3,
        },
        PathRecord::Input {
            id: NodeId(4),
            input: &input_2,
        },
        PathRecord::Op {
            id: NodeId(5),
            op: &op,
        },
    ])
    .expect("归约应成功");

    let inspection = ctx.inspect();
    assert_eq!(
        inspection,
        ContextInspection {
            entries: vec![
                EffectiveEntrySummary::Input {
                    node: NodeId(1),
                    channel: ch("tui"),
                    text_bytes: "你好".len(),
                    image_count: 2,
                    image_bytes: 200,
                },
                EffectiveEntrySummary::Step {
                    node: NodeId(2),
                    text_bytes: "正文".len(),
                    reasoning_bytes: "推理".len(),
                    tool_call_count: 6,
                    tool_result_bytes: expected_tool_result_bytes,
                },
                EffectiveEntrySummary::Input {
                    node: NodeId(4),
                    channel: ch("tui"),
                    text_bytes: 0,
                    image_count: 1,
                    image_bytes: 300,
                },
            ],
            operated_nodes: vec![OperatedNode {
                node: NodeId(3),
                status: NodeStatus::Omitted,
            }],
            channel_counts: BTreeMap::from([(ch("tui"), 2)]),
            total_text_bytes: "你好".len()
                + "正文".len()
                + "推理".len()
                + expected_tool_result_bytes,
            images: vec![img_a, img_a, img_b],
            total_image_bytes: 500,
        }
    );
}

// ============================================================================
// 5. project() 多模态包装形态、属性转义与正文闭合标记转义黄金测试
// ============================================================================

#[test]
fn project_wraps_all_multimodal_shapes_and_escapes_channel_and_close_tags() {
    let img_1 = img(1, 100);
    let img_2 = img(2, 200);

    // 1) 单文本 + 特殊字符 Channel + 正文闭合标记转义（含首尾空行与多层反斜杠）
    let ch_special = ch("web:https://a.test/?x=1&y=\"2\"<3>");
    let body = "\n</lattice-context>\n\\</lattice-context>\n </lattice-context>\n</lattice-context> \n正文\n";
    let expected_body = "\n\\</lattice-context>\n\\\\</lattice-context>\n </lattice-context>\n</lattice-context> \n正文\n";
    let open_special =
        "<lattice-context channel=\"web:https://a.test/?x=1&amp;y=&quot;2&quot;&lt;3&gt;\">";

    let input_text = ContextInput::new(ch_special, vec![text_sem(body)]).unwrap();
    let input_img_only = ContextInput::new(ch("screenshot"), vec![image_sem(img_1)]).unwrap();
    let input_text_img = ContextInput::new(
        ch("tui"),
        vec![text_sem("看图\n</lattice-context>"), image_sem(img_1)],
    )
    .unwrap();
    let input_img_text = ContextInput::new(
        ch("tui"),
        vec![image_sem(img_1), text_sem("</lattice-context>\n说明")],
    )
    .unwrap();
    let input_text_img_text = ContextInput::new(
        ch("tui"),
        vec![text_sem("前文"), image_sem(img_1), text_sem("后文")],
    )
    .unwrap();
    let input_img_text_img = ContextInput::new(
        ch("tui"),
        vec![
            image_sem(img_1),
            text_sem("</lattice-context>"),
            image_sem(img_2),
        ],
    )
    .unwrap();

    let ctx = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input_text,
        },
        PathRecord::Input {
            id: NodeId(2),
            input: &input_img_only,
        },
        PathRecord::Input {
            id: NodeId(3),
            input: &input_text_img,
        },
        PathRecord::Input {
            id: NodeId(4),
            input: &input_img_text,
        },
        PathRecord::Input {
            id: NodeId(5),
            input: &input_text_img_text,
        },
        PathRecord::Input {
            id: NodeId(6),
            input: &input_img_text_img,
        },
    ])
    .expect("归约应成功");

    let projected = ctx.project();
    assert_eq!(
        projected,
        vec![
            // [Text(t)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![text_part(&format!(
                    "{open_special}\n{expected_body}\n</lattice-context>"
                ))],
            )),
            // [Image(I)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![
                    text_part("<lattice-context channel=\"screenshot\">"),
                    MessagePart::semantic_only(image_sem(img_1)),
                    text_part("</lattice-context>"),
                ],
            )),
            // [Text(t), Image(I)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![
                    text_part("<lattice-context channel=\"tui\">\n看图\n\\</lattice-context>"),
                    MessagePart::semantic_only(image_sem(img_1)),
                    text_part("</lattice-context>"),
                ],
            )),
            // [Image(I), Text(t)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![
                    text_part("<lattice-context channel=\"tui\">"),
                    MessagePart::semantic_only(image_sem(img_1)),
                    text_part("\\</lattice-context>\n说明\n</lattice-context>"),
                ],
            )),
            // [Text(t1), Image(I), Text(t2)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![
                    text_part("<lattice-context channel=\"tui\">\n前文"),
                    MessagePart::semantic_only(image_sem(img_1)),
                    text_part("后文\n</lattice-context>"),
                ],
            )),
            // [Image(I1), Text(tm), Image(I2)]
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![
                    text_part("<lattice-context channel=\"tui\">"),
                    MessagePart::semantic_only(image_sem(img_1)),
                    text_part("\\</lattice-context>"),
                    MessagePart::semantic_only(image_sem(img_2)),
                    text_part("</lattice-context>"),
                ],
            )),
        ],
        "全部多模态包装形态、属性转义与正文闭合标记转义必须精确匹配黄金输出"
    );

    // 经 ReplaceImage 替换为闭合标记文本时，投影阶段同样执行转义且重复归约结果确定一致
    let op_close_tag = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_image(NodeId(2), img_1, Some("</lattice-context>".to_owned()))
                .unwrap(),
        ],
    )
    .unwrap();
    let path_with_replace = [
        PathRecord::Input {
            id: NodeId(2),
            input: &input_img_only,
        },
        PathRecord::Op {
            id: NodeId(7),
            op: &op_close_tag,
        },
    ];
    let first = resolve(&path_with_replace).expect("第一次归约应成功");
    let second = resolve(&path_with_replace).expect("第二次归约应成功");
    assert_eq!(first.project(), second.project(), "纯函数投影必须确定一致");
    assert_eq!(
        first.project(),
        vec![ConversationItem::Message(NativeMessage::new(
            MessageRole::User,
            None,
            vec![text_part(
                "<lattice-context channel=\"screenshot\">\n\\</lattice-context>\n</lattice-context>"
            )],
        ))]
    );
}

#[test]
fn project_escapes_crlf_and_trailing_cr_close_tags_preserving_line_endings() {
    let crlf_body =
        "a\r\n</lattice-context>\r\n\\</lattice-context>\r\n </lattice-context>\r\nb\r\n";
    let expected_crlf_body =
        "a\r\n\\</lattice-context>\r\n\\\\</lattice-context>\r\n </lattice-context>\r\nb\r\n";

    let trailing_cr_body = "</lattice-context>\r";
    let expected_trailing_cr_body = "\\</lattice-context>\r";

    let mixed_body = "</lattice-context>\n</lattice-context>\r\n末行";
    let expected_mixed_body = "\\</lattice-context>\n\\</lattice-context>\r\n末行";

    let input_crlf = ContextInput::new(ch("tui"), vec![text_sem(crlf_body)]).unwrap();
    let input_cr = ContextInput::new(ch("tui"), vec![text_sem(trailing_cr_body)]).unwrap();
    let input_mixed = ContextInput::new(ch("tui"), vec![text_sem(mixed_body)]).unwrap();

    let ctx = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &input_crlf,
        },
        PathRecord::Input {
            id: NodeId(2),
            input: &input_cr,
        },
        PathRecord::Input {
            id: NodeId(3),
            input: &input_mixed,
        },
    ])
    .expect("CRLF 正文路径归约应成功");

    assert_eq!(
        ctx.project(),
        vec![
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![text_part(&format!(
                    "<lattice-context channel=\"tui\">\n{expected_crlf_body}\n</lattice-context>"
                ))],
            )),
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![text_part(&format!(
                    "<lattice-context channel=\"tui\">\n{expected_trailing_cr_body}\n</lattice-context>"
                ))],
            )),
            ConversationItem::Message(NativeMessage::new(
                MessageRole::User,
                None,
                vec![text_part(&format!(
                    "<lattice-context channel=\"tui\">\n{expected_mixed_body}\n</lattice-context>"
                ))],
            )),
        ],
        "CRLF 与末尾 CR 闭合标记均须前置反斜杠转义且严格保留原始换行序列"
    );
}

// ============================================================================
// 7. ContextCursor 增量推进、回滚、原子零污染与多分叉树等价性黄金测试
// ============================================================================

#[test]
fn context_cursor_covers_all_seven_edits_atomic_rollback_and_empty_projection_tracking() {
    let img_a = img(0x11, 512);
    let img_b = img(0x22, 1024);

    let input_1 =
        ContextInput::new(ch("tui"), vec![text_sem("首条提问"), image_sem(img_a)]).unwrap();
    let input_2 = ContextInput::new(ch("screenshot"), vec![image_sem(img_b)]).unwrap();

    let call_1 = bound_call(inv(INV_1), "read_file", 0, json!({"path": "a.rs"}));
    let call_2 = bound_call(inv(INV_2), "write_file", 1, json!({"path": "b.rs"}));
    let step_3 = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("步骤三推理", Some("sig-3")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_1 }),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_2 }),
            text_part("步骤三说明"),
        ],
        vec![
            json_result(inv(INV_1), "read_file", json!("原始结果")),
            StoredToolResult {
                invocation_id: inv(INV_2),
                name: "write_file".to_owned(),
                payload: ResultPayload::Failed(ToolError {
                    code: "permission_denied".to_owned(),
                    message: "无权写入".to_owned(),
                }),
            },
        ],
    );

    // 仅含推理与单次工具调用的 Step：移出该调用后伴随清洗剥离推理，整条变为 SkippedEmpty。
    let call_3 = bound_call(inv(INV_3), "stat_file", 0, json!({"path": "c.rs"}));
    let step_4 = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("仅推理与单调用", Some("sig-4")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_3 }),
        ],
        vec![json_result(inv(INV_3), "stat_file", json!({"ok": true}))],
    );

    // 仅含推理的 Step：StripReasoning 后立即变为 SkippedEmpty。
    let step_5_reasoning_only = step_with_parts(
        Some(sample_origin()),
        vec![reasoning_part("纯推理步骤", Some("sig-5"))],
        vec![],
    );
    let step_6 = step_with_parts(None, vec![text_part("最终结论")], vec![]);

    fn assert_matches_prefix(cursor: &ContextCursor, prefix: &[PathRecord<'_>], label: &str) {
        let actual = cursor.clone().into_effective();
        let expected = resolve(prefix).expect("合法前缀应归约成功");
        assert_eq!(actual, expected, "{label}：游标状态必须与 resolve 完全一致");
        assert_eq!(
            actual.inspect(),
            expected.inspect(),
            "{label}：inspect 结果必须完全一致"
        );
        assert_eq!(
            actual.project(),
            expected.project(),
            "{label}：project 结果必须完全一致"
        );
        assert_eq!(
            cursor.has_projected_items(),
            !expected.project().is_empty(),
            "{label}：has_projected_items 必须与 !project().is_empty() 严格等价"
        );
    }

    fn push_step<'a>(
        cursor: &mut ContextCursor,
        prefix: &mut Vec<PathRecord<'a>>,
        undos: &mut Vec<lattice_context::ContextUndo>,
        record: PathRecord<'a>,
        label: &str,
    ) {
        let undo = cursor.advance(record.clone()).expect("合法推进应成功");
        prefix.push(record);
        undos.push(undo);
        assert_matches_prefix(cursor, prefix, label);
    }

    let mut cursor = ContextCursor::new();
    let mut prefix: Vec<PathRecord<'_>> = Vec::new();
    let mut undos = Vec::new();
    assert!(!cursor.has_projected_items(), "空游标不应有投影条目");
    assert_matches_prefix(&cursor, &prefix, "空游标");

    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Input {
            id: NodeId(1),
            input: &input_1,
        },
        "推进 Input(1)",
    );
    assert!(cursor.has_projected_items());
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Input {
            id: NodeId(2),
            input: &input_2,
        },
        "推进纯图 Input(2)",
    );
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Step {
            id: NodeId(3),
            content: step_3,
        },
        "推进 Step(3)",
    );
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Step {
            id: NodeId(4),
            content: step_4,
        },
        "推进 Step(4)",
    );
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Step {
            id: NodeId(5),
            content: step_5_reasoning_only,
        },
        "推进纯推理 Step(5)",
    );
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Step {
            id: NodeId(6),
            content: step_6,
        },
        "推进 Step(6)",
    );

    // 1) 原子零污染测试 A：同一 ContextOp 先两次修改同一条目 Input(1)，第 3 步失败后状态必须原样恢复。
    let before_fail_a = cursor.clone().into_effective();
    let failing_same_node_op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_image(NodeId(1), img_a, None).unwrap(),
            ContextEdit::omit_node(NodeId(1)),
            ContextEdit::replace_input(NodeId(1), vec![text_sem("已移出后不得替换")]).unwrap(),
        ],
    )
    .unwrap();
    let err_a = cursor
        .advance(PathRecord::Op {
            id: NodeId(7),
            op: &failing_same_node_op,
        })
        .expect_err("同条目先移出后替换必须报错");
    assert_eq!(
        err_a,
        ContextError::NodeAlreadyOmitted { node: NodeId(1) },
        "同条目先移出后替换应返回 NodeAlreadyOmitted"
    );
    assert_eq!(
        cursor.clone().into_effective(),
        before_fail_a,
        "多编辑 Op 中途失败时游标状态必须零污染"
    );
    assert_matches_prefix(&cursor, &prefix, "同条目 Op 失败回滚后");

    // 2) 原子零污染测试 B：同一 ContextOp 把全部有效条目清空使 projected_count 归零后在末步失败。
    let before_fail_b = cursor.clone().into_effective();
    let failing_drain_all_op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_node(NodeId(1)),
            ContextEdit::replace_image(NodeId(2), img_b, None).unwrap(),
            ContextEdit::omit_node(NodeId(3)),
            ContextEdit::omit_invocation(inv(INV_3)),
            ContextEdit::strip_reasoning(NodeId(5)),
            ContextEdit::omit_node(NodeId(6)),
            ContextEdit::omit_node(NodeId(999)),
        ],
    )
    .unwrap();
    let err_b = cursor
        .advance(PathRecord::Op {
            id: NodeId(7),
            op: &failing_drain_all_op,
        })
        .expect_err("清空全部条目后引用未知节点必须报错");
    assert_eq!(
        err_b,
        ContextError::UnknownNode { node: NodeId(999) },
        "清空全部条目后引用未知节点应返回 UnknownNode"
    );
    assert!(
        cursor.has_projected_items(),
        "原子回滚后 projected_count 必须恢复非零"
    );
    assert_eq!(
        cursor.clone().into_effective(),
        before_fail_b,
        "清空全部条目后失败必须逐项逆序零污染回滚"
    );
    assert_matches_prefix(&cursor, &prefix, "全清空 Op 失败回滚后");

    // 3) 合法推进覆盖全部 7 种 ContextEdit 变体（复用失败 Op 未登记的 NodeId(7) 顺带证实未泄漏 node_kinds）。
    let op_all_seven = ContextOp::new(
        ch("tui"),
        vec![
            ContextEdit::replace_image(NodeId(1), img_a, Some("[图片已压缩]".to_owned())).unwrap(),
            ContextEdit::replace_input(NodeId(1), vec![text_sem("精简后的首条输入")]).unwrap(),
            ContextEdit::replace_image(NodeId(2), img_b, None).unwrap(),
            ContextEdit::replace_tool_result(inv(INV_1), "精简工具返回").unwrap(),
            ContextEdit::omit_invocation(inv(INV_2)),
            ContextEdit::strip_reasoning(NodeId(3)),
            ContextEdit::omit_invocation(inv(INV_3)),
            ContextEdit::strip_reasoning(NodeId(5)),
            ContextEdit::replace_step(NodeId(6), "精简结论").unwrap(),
        ],
    )
    .unwrap();
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Op {
            id: NodeId(7),
            op: &op_all_seven,
        },
        "推进覆盖全 7 类编辑的 Op(7)",
    );
    assert!(
        cursor.has_projected_items(),
        "尚余 Input(1)/Step(3)/Step(6)"
    );

    // 4) 通过 OmitNode 移出剩余全部有效条目，核验 has_projected_items 变为 false。
    let op_empty_all = ContextOp::new(
        ch("tui"),
        vec![
            ContextEdit::omit_node(NodeId(1)),
            ContextEdit::omit_node(NodeId(3)),
            ContextEdit::omit_node(NodeId(6)),
        ],
    )
    .unwrap();
    push_step(
        &mut cursor,
        &mut prefix,
        &mut undos,
        PathRecord::Op {
            id: NodeId(8),
            op: &op_empty_all,
        },
        "推进清空剩余条目的 Op(8)",
    );
    assert!(
        !cursor.has_projected_items(),
        "全部条目被 OmitNode / ReplaceImage(None) / StripReasoning / OmitInvocation 清空后应为 false"
    );

    // 5) 严格逆序回滚全部推进并逐层核验与 resolve 完全等价。
    while let Some(undo) = undos.pop() {
        cursor.rollback(undo);
        prefix.pop();
        assert_matches_prefix(
            &cursor,
            &prefix,
            &format!("回滚至前缀长度 {}", prefix.len()),
        );
    }
    assert!(!cursor.has_projected_items(), "全部回滚至根后必须为空");
}

#[test]
fn context_cursor_matches_resolve_at_every_node_in_multi_branch_tree() {
    let img_a = img(0x33, 256);
    let input_root =
        ContextInput::new(ch("tui"), vec![text_sem("共享前缀输入"), image_sem(img_a)]).unwrap();
    let call_shared = bound_call(inv(INV_1), "search", 0, json!({"q": "abc"}));
    let step_shared = step_with_parts(
        Some(sample_origin()),
        vec![
            reasoning_part("共享前缀推理", Some("sig-shared")),
            MessagePart::semantic_only(MessageSemantic::ToolCall { call: call_shared }),
            text_part("共享前缀回复"),
        ],
        vec![json_result(inv(INV_1), "search", json!(["hit"]))],
    );

    // 分叉 A：编辑共享前缀后继续新增 Step 与子分叉
    let op_branch_a = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::replace_image(NodeId(1), img_a, None).unwrap(),
            ContextEdit::replace_tool_result(inv(INV_1), "分支A摘要").unwrap(),
        ],
    )
    .unwrap();
    let input_a1 = ContextInput::new(ch("cli"), vec![text_sem("分支A1输入")]).unwrap();
    let op_branch_a2 = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_node(NodeId(1)),
            ContextEdit::omit_node(NodeId(2)),
        ],
    )
    .unwrap();

    // 分叉 B：对同一共享前缀施加互斥编辑（StripReasoning + ReplaceStep），与分支 A 隔离
    let op_branch_b = ContextOp::new(
        ch("tui"),
        vec![
            ContextEdit::strip_reasoning(NodeId(2)),
            ContextEdit::replace_step(NodeId(2), "分支B精简步").unwrap(),
        ],
    )
    .unwrap();
    let call_b = bound_call(inv(INV_2), "fetch", 0, json!({"id": 2}));
    let step_branch_b = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: call_b,
        })],
        vec![json_result(inv(INV_2), "fetch", json!("body"))],
    );
    let op_branch_b_leaf =
        ContextOp::new(ch("tui"), vec![ContextEdit::omit_invocation(inv(INV_2))]).unwrap();

    // 分叉 C：重用分支 B 已经用过的 INV_2（不同分支上合法，验证 rollback 已正确清理 invocation_owner）
    let step_branch_c = step_with_parts(
        None,
        vec![MessagePart::semantic_only(MessageSemantic::ToolCall {
            call: bound_call(inv(INV_2), "fetch", 0, json!({"id": 3})),
        })],
        vec![json_result(inv(INV_2), "fetch", json!("branch-c"))],
    );

    enum TreeNode<'a> {
        Record {
            record: PathRecord<'a>,
            children: Vec<TreeNode<'a>>,
        },
    }

    let tree = TreeNode::Record {
        record: PathRecord::Input {
            id: NodeId(1),
            input: &input_root,
        },
        children: vec![TreeNode::Record {
            record: PathRecord::Step {
                id: NodeId(2),
                content: step_shared,
            },
            children: vec![
                TreeNode::Record {
                    record: PathRecord::Op {
                        id: NodeId(3),
                        op: &op_branch_a,
                    },
                    children: vec![
                        TreeNode::Record {
                            record: PathRecord::Input {
                                id: NodeId(4),
                                input: &input_a1,
                            },
                            children: vec![],
                        },
                        TreeNode::Record {
                            record: PathRecord::Op {
                                id: NodeId(5),
                                op: &op_branch_a2,
                            },
                            children: vec![],
                        },
                    ],
                },
                TreeNode::Record {
                    record: PathRecord::Op {
                        id: NodeId(6),
                        op: &op_branch_b,
                    },
                    children: vec![TreeNode::Record {
                        record: PathRecord::Step {
                            id: NodeId(7),
                            content: step_branch_b,
                        },
                        children: vec![TreeNode::Record {
                            record: PathRecord::Op {
                                id: NodeId(8),
                                op: &op_branch_b_leaf,
                            },
                            children: vec![],
                        }],
                    }],
                },
                TreeNode::Record {
                    record: PathRecord::Step {
                        id: NodeId(9),
                        content: step_branch_c,
                    },
                    children: vec![],
                },
            ],
        }],
    };

    enum Action<'a> {
        Enter(&'a TreeNode<'a>),
        Exit(lattice_context::ContextUndo),
    }

    let mut cursor = ContextCursor::new();
    let mut prefix: Vec<PathRecord<'_>> = Vec::new();
    let mut visited = 0usize;
    let mut stack = vec![Action::Enter(&tree)];

    while let Some(action) = stack.pop() {
        match action {
            Action::Enter(TreeNode::Record { record, children }) => {
                let undo = cursor
                    .advance(record.clone())
                    .expect("多分叉树中所有合法分支推进均应成功");
                prefix.push(record.clone());
                visited += 1;

                let actual = cursor.clone().into_effective();
                let expected = resolve(&prefix).expect("根路径独立 resolve 应成功");
                assert_eq!(
                    actual, expected,
                    "第 {visited} 个访问节点归约结果必须与 resolve 一致"
                );
                assert_eq!(actual.inspect(), expected.inspect());
                assert_eq!(actual.project(), expected.project());
                assert_eq!(
                    cursor.has_projected_items(),
                    !expected.project().is_empty(),
                    "第 {visited} 个访问节点 has_projected_items 必须与投影非空等价"
                );

                stack.push(Action::Exit(undo));
                for child in children.iter().rev() {
                    stack.push(Action::Enter(child));
                }
            }
            Action::Exit(undo) => {
                cursor.rollback(undo);
                prefix.pop();
                let actual = cursor.clone().into_effective();
                let expected = resolve(&prefix).expect("回退后父前缀 resolve 应成功");
                assert_eq!(actual, expected, "回滚后状态必须与父节点 resolve 完全一致");
                assert_eq!(cursor.has_projected_items(), !expected.project().is_empty());
            }
        }
    }

    assert_eq!(visited, 9, "应精确遍历全部 9 个树节点");
    assert!(
        !cursor.has_projected_items(),
        "遍历结束后游标必须完全回到根空态"
    );
}

#[test]
fn large_step_64_tool_result_batch_edit_and_failure_rollback_across_all_three_paths() {
    fn numbered_inv(idx: usize) -> InvocationId {
        InvocationId::parse(&format!("00000000-0000-4000-8000-{:012x}", idx + 1))
            .expect("构造测试 InvocationId")
    }

    fn build_large_step(last_not_executed: bool) -> StepContent {
        const TWO_MIB: usize = 2 * 1024 * 1024;
        let large_text = "x".repeat(TWO_MIB);
        let mut parts = Vec::with_capacity(66);
        parts.push(reasoning_part("大步推理", Some("large-step-reasoning-sig")));
        parts.push(MessagePart {
            semantic: text_sem(&large_text),
            replay_state: Some(OpaqueProviderState::new("large-text-sig").unwrap()),
        });

        let mut results = Vec::with_capacity(64);
        for i in 0..64usize {
            let invocation = numbered_inv(i);
            let name = format!("tool_{i}");
            parts.push(MessagePart {
                semantic: MessageSemantic::ToolCall {
                    call: bound_call(invocation, &name, (i + 2) as u32, json!({ "idx": i })),
                },
                replay_state: Some(OpaqueProviderState::new(format!("call-sig-{i}")).unwrap()),
            });

            if last_not_executed && i == 63 {
                results.push(StoredToolResult {
                    invocation_id: invocation,
                    name,
                    payload: ResultPayload::NotExecuted,
                });
            } else if i % 2 == 0 {
                results.push(json_result(
                    invocation,
                    &name,
                    json!(format!("原始成功输出-{i}-{}", "a".repeat(2048))),
                ));
            } else {
                results.push(StoredToolResult {
                    invocation_id: invocation,
                    name,
                    payload: ResultPayload::Failed(ToolError {
                        code: format!("err_code_{i}"),
                        message: format!("原始失败详情-{i}-{}", "e".repeat(2048)),
                    }),
                });
            }
        }

        step_with_parts(Some(sample_origin()), parts, results)
    }

    // 未触碰的前置大节点，用于验证 validate_op 的按需 CoW 不复制未编辑历史。
    let prefix_input =
        ContextInput::new(ch("tui"), vec![text_sem(&"p".repeat(256 * 1024))]).unwrap();
    let untouched_step = step_with_parts(None, vec![text_part(&"u".repeat(512 * 1024))], vec![]);
    let large_step = build_large_step(false);

    let batch_op = ContextOp::new(
        ch("cli"),
        (0..64usize)
            .map(|i| {
                ContextEdit::replace_tool_result(numbered_inv(i), format!("精简结果-{i}")).unwrap()
            })
            .collect(),
    )
    .unwrap();

    let base_path = [
        PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: untouched_step.clone(),
        },
        PathRecord::Step {
            id: NodeId(3),
            content: large_step.clone(),
        },
    ];
    let full_path = [
        PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: untouched_step.clone(),
        },
        PathRecord::Step {
            id: NodeId(3),
            content: large_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(4),
            op: &batch_op,
        },
    ];

    // 1) 三条路径（validate_op / resolve / ContextCursor::advance + rollback）成功语义完全一致。
    let base_ctx = resolve(&base_path).expect("大步基线路径归约应成功");
    base_ctx
        .validate_op(&batch_op)
        .expect("64 条 ReplaceToolResult 批量编辑必须通过 validate_op");

    let resolved = resolve(&full_path).expect("64 条 ReplaceToolResult 批量归约应成功");
    let projected = resolved.project();
    assert_eq!(projected.len(), 3);
    match &projected[2] {
        ConversationItem::Step(step_content) => {
            assert_eq!(
                step_content.assistant, large_step.assistant,
                "ReplaceToolResult 不得改动 2 MiB 助手消息、provider_origin、推理或任何 replay_state"
            );
            assert_eq!(step_content.results.len(), 64);
            for (i, item) in step_content.results.iter().enumerate() {
                assert_eq!(item.invocation_id, numbered_inv(i));
                let expected_text = format!("精简结果-{i}");
                if i % 2 == 0 {
                    let expected_value = Value::String(expected_text);
                    let expected_bytes = canonical_json(&expected_value);
                    assert_eq!(
                        item.payload,
                        ResultPayload::Succeeded(SuccessContent::Json {
                            value: expected_value,
                            digest: tool_content_digest(&expected_bytes),
                            byte_length: expected_bytes.len() as u64,
                        })
                    );
                } else {
                    assert_eq!(
                        item.payload,
                        ResultPayload::Failed(ToolError {
                            code: format!("err_code_{i}"),
                            message: expected_text,
                        })
                    );
                }
            }
        }
        other => panic!("期望投影为 Step，实际为 {other:?}"),
    }

    let mut cursor = ContextCursor::new();
    let u1 = cursor
        .advance(PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        })
        .unwrap();
    let u2 = cursor
        .advance(PathRecord::Step {
            id: NodeId(2),
            content: untouched_step.clone(),
        })
        .unwrap();
    let u3 = cursor
        .advance(PathRecord::Step {
            id: NodeId(3),
            content: large_step.clone(),
        })
        .unwrap();
    let before_op = cursor.clone().into_effective();
    assert_eq!(before_op, base_ctx);

    let u4 = cursor
        .advance(PathRecord::Op {
            id: NodeId(4),
            op: &batch_op,
        })
        .expect("ContextCursor 推进 64 条批量 ReplaceToolResult 应成功");
    let after_op = cursor.clone().into_effective();
    assert_eq!(after_op, resolved);
    assert_eq!(after_op.inspect(), resolved.inspect());
    assert_eq!(after_op.project(), projected);
    assert!(cursor.has_projected_items());

    // 同一 Step 上连续多条 OmitInvocation 的推进与逆序回滚亦须精确恢复原始结果序列与索引。
    let omit_pair_op = ContextOp::new(
        ch("cli"),
        vec![
            ContextEdit::omit_invocation(numbered_inv(0)),
            ContextEdit::omit_invocation(numbered_inv(1)),
            ContextEdit::omit_invocation(numbered_inv(63)),
        ],
    )
    .unwrap();
    let u5 = cursor
        .advance(PathRecord::Op {
            id: NodeId(5),
            op: &omit_pair_op,
        })
        .expect("连续多条 OmitInvocation 推进应成功");
    assert_eq!(
        cursor.clone().into_effective().project().len(),
        3,
        "仍保留剩余 61 次工具调用与正文"
    );
    cursor.rollback(u5);
    assert_eq!(
        cursor.clone().into_effective(),
        after_op,
        "连续多条 OmitInvocation 回滚后必须逐字节恢复到 Op(4) 后状态"
    );

    cursor.rollback(u4);
    assert_eq!(
        cursor.clone().into_effective(),
        before_op,
        "64 条批量 ReplaceToolResult 回滚后必须逐字段恢复为推进前状态"
    );
    cursor.rollback(u3);
    cursor.rollback(u2);
    cursor.rollback(u1);
    assert!(!cursor.has_projected_items());

    // 2) 第 64 条编辑触发 ToolResultNotReplaceable（NotExecuted）：三条路径错误一致且前 63 步原子无损回滚。
    let step_with_not_exec = build_large_step(true);
    let expected_err = ContextError::ToolResultNotReplaceable {
        invocation: numbered_inv(63),
        outcome: ToolResultOutcome::NotExecuted,
    };
    let bad_base = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        },
        PathRecord::Step {
            id: NodeId(3),
            content: step_with_not_exec.clone(),
        },
    ])
    .expect("含 NotExecuted 槽位的大步基线应归约成功");
    let bad_base_snapshot = bad_base.clone();
    assert_eq!(
        bad_base.validate_op(&batch_op),
        Err(expected_err.clone()),
        "validate_op 在第 64 条 NotExecuted 处必须报错"
    );
    assert_eq!(
        bad_base, bad_base_snapshot,
        "validate_op 失败后原 EffectiveContext 不得变化"
    );
    assert_eq!(
        resolve(&[
            PathRecord::Input {
                id: NodeId(1),
                input: &prefix_input,
            },
            PathRecord::Step {
                id: NodeId(3),
                content: step_with_not_exec.clone(),
            },
            PathRecord::Op {
                id: NodeId(4),
                op: &batch_op,
            },
        ]),
        Err(expected_err.clone()),
        "resolve 在第 64 条 NotExecuted 处必须返回相同错误"
    );

    let mut fail_cursor = ContextCursor::new();
    fail_cursor
        .advance(PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        })
        .unwrap();
    fail_cursor
        .advance(PathRecord::Step {
            id: NodeId(3),
            content: step_with_not_exec,
        })
        .unwrap();
    let before_fail = fail_cursor.clone().into_effective();
    let cursor_err = fail_cursor
        .advance(PathRecord::Op {
            id: NodeId(4),
            op: &batch_op,
        })
        .expect_err("第 64 条 NotExecuted 必须导致 ContextCursor::advance 报错");
    assert_eq!(cursor_err, expected_err);
    assert_eq!(
        fail_cursor.clone().into_effective(),
        before_fail,
        "第 64 条失败时前 63 条 ReplaceToolResult 必须原子回滚、零污染"
    );

    // 3) 第 64 条编辑引用未知 InvocationId：三条路径同样返回 UnknownInvocation 且原子回滚。
    let unknown_inv = numbered_inv(999);
    let mut unknown_edits: Vec<ContextEdit> = (0..63usize)
        .map(|i| ContextEdit::replace_tool_result(numbered_inv(i), format!("临时-{i}")).unwrap())
        .collect();
    unknown_edits.push(ContextEdit::replace_tool_result(unknown_inv, "无效").unwrap());
    let unknown_op = ContextOp::new(ch("cli"), unknown_edits).unwrap();
    let expected_unknown = ContextError::UnknownInvocation {
        invocation: unknown_inv,
    };
    assert_eq!(
        bad_base.validate_op(&unknown_op),
        Err(expected_unknown.clone())
    );
    let cursor_unknown_err = fail_cursor
        .advance(PathRecord::Op {
            id: NodeId(4),
            op: &unknown_op,
        })
        .expect_err("第 64 条未知调用必须报错");
    assert_eq!(cursor_unknown_err, expected_unknown);
    assert_eq!(
        fail_cursor.clone().into_effective(),
        before_fail,
        "未知调用报错时前 63 步修改同样必须原子零污染回滚"
    );

    // 4) 单个 ContextOp 批量包含全部 64 条 OmitInvocation：三条路径一致且回滚逐字段无损恢复。
    let omit_all_64_op = ContextOp::new(
        ch("cli"),
        (0..64usize)
            .map(|i| ContextEdit::omit_invocation(numbered_inv(i)))
            .collect(),
    )
    .unwrap();
    base_ctx
        .validate_op(&omit_all_64_op)
        .expect("64 条批量 OmitInvocation 必须通过 validate_op");
    let resolved_omit_64 = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        },
        PathRecord::Step {
            id: NodeId(2),
            content: untouched_step.clone(),
        },
        PathRecord::Step {
            id: NodeId(3),
            content: large_step.clone(),
        },
        PathRecord::Op {
            id: NodeId(4),
            op: &omit_all_64_op,
        },
    ])
    .expect("64 条批量 OmitInvocation 归约应成功");
    match &resolved_omit_64.project()[2] {
        ConversationItem::Step(step_content) => {
            assert!(
                step_content.assistant.provider_origin.is_none(),
                "OmitInvocation 清洗后必须清除 provider_origin"
            );
            assert!(
                step_content.results.is_empty(),
                "全部 64 个工具结果必须成对移出"
            );
            assert_eq!(
                step_content.assistant.parts,
                vec![text_part(&"x".repeat(2 * 1024 * 1024))],
                "必须保留 2 MiB 正文并剥离全部推理、工具调用与 replay_state"
            );
        }
        other => panic!("期望投影为 Step，实际为 {other:?}"),
    }

    let mut omit_cursor = ContextCursor::new();
    omit_cursor
        .advance(PathRecord::Input {
            id: NodeId(1),
            input: &prefix_input,
        })
        .unwrap();
    omit_cursor
        .advance(PathRecord::Step {
            id: NodeId(2),
            content: untouched_step.clone(),
        })
        .unwrap();
    omit_cursor
        .advance(PathRecord::Step {
            id: NodeId(3),
            content: large_step.clone(),
        })
        .unwrap();
    let before_omit_64 = omit_cursor.clone().into_effective();
    let u_omit_64 = omit_cursor
        .advance(PathRecord::Op {
            id: NodeId(4),
            op: &omit_all_64_op,
        })
        .expect("ContextCursor 推进 64 条批量 OmitInvocation 应成功");
    assert_eq!(omit_cursor.clone().into_effective(), resolved_omit_64);
    assert_eq!(
        omit_cursor.clone().into_effective().inspect(),
        resolved_omit_64.inspect()
    );
    assert_eq!(
        omit_cursor.clone().into_effective().project(),
        resolved_omit_64.project()
    );
    omit_cursor.rollback(u_omit_64);
    assert_eq!(
        omit_cursor.clone().into_effective(),
        before_omit_64,
        "64 条批量 OmitInvocation 回滚后必须完整恢复原 2 MiB 助手消息、provider_origin、replay_state 与 64 个结果"
    );

    // 5) 单 ContextOp 前 63 条合法 OmitInvocation、第 64 条重复 OmitInvocation(0) 触发失败：
    //    三条路径错误一致且 ContextCursor 前 63 步原子无损回滚。
    let mut omit_63_then_dup: Vec<ContextEdit> = (0..63usize)
        .map(|i| ContextEdit::omit_invocation(numbered_inv(i)))
        .collect();
    omit_63_then_dup.push(ContextEdit::omit_invocation(numbered_inv(0)));
    let omit_dup_op = ContextOp::new(ch("cli"), omit_63_then_dup).unwrap();
    let expected_dup_err = ContextError::InvocationAlreadyOmitted {
        invocation: numbered_inv(0),
    };
    assert_eq!(
        base_ctx.validate_op(&omit_dup_op),
        Err(expected_dup_err.clone()),
        "validate_op 在第 64 条重复 OmitInvocation 处必须报错"
    );
    assert_eq!(
        resolve(&[
            PathRecord::Input {
                id: NodeId(1),
                input: &prefix_input,
            },
            PathRecord::Step {
                id: NodeId(2),
                content: untouched_step.clone(),
            },
            PathRecord::Step {
                id: NodeId(3),
                content: large_step.clone(),
            },
            PathRecord::Op {
                id: NodeId(4),
                op: &omit_dup_op,
            },
        ]),
        Err(expected_dup_err.clone()),
        "resolve 在第 64 条重复 OmitInvocation 处必须返回相同错误"
    );
    let omit_dup_err = omit_cursor
        .advance(PathRecord::Op {
            id: NodeId(4),
            op: &omit_dup_op,
        })
        .expect_err("ContextCursor 在第 64 条重复 OmitInvocation 处必须报错");
    assert_eq!(omit_dup_err, expected_dup_err);
    assert_eq!(
        omit_cursor.clone().into_effective(),
        before_omit_64,
        "第 64 条重复 OmitInvocation 失败后前 63 步修改必须原子零污染回滚"
    );

    // 6) 单 ContextOp 对含大文本 + 8 张图的 Input 连续执行 8 条 ReplaceImage（含第 8 条故意失败回滚）。
    let eight_imgs: Vec<ImageRef> = (0..8u8).map(|i| img(0x40 + i, 1024)).collect();
    let mut multi_img_parts = vec![text_sem(&"m".repeat(512 * 1024))];
    for &image in &eight_imgs {
        multi_img_parts.push(image_sem(image));
    }
    let large_input = ContextInput::new(ch("tui"), multi_img_parts).unwrap();
    let replace_8_op = ContextOp::new(
        ch("cli"),
        eight_imgs
            .iter()
            .enumerate()
            .map(|(i, &image)| {
                let replacement = if i % 2 == 0 {
                    Some(format!("[图{i}]"))
                } else {
                    None
                };
                ContextEdit::replace_image(NodeId(1), image, replacement).unwrap()
            })
            .collect(),
    )
    .unwrap();

    let img_base = resolve(&[PathRecord::Input {
        id: NodeId(1),
        input: &large_input,
    }])
    .unwrap();
    img_base
        .validate_op(&replace_8_op)
        .expect("8 条连续 ReplaceImage 必须通过 validate_op");
    let resolved_8 = resolve(&[
        PathRecord::Input {
            id: NodeId(1),
            input: &large_input,
        },
        PathRecord::Op {
            id: NodeId(2),
            op: &replace_8_op,
        },
    ])
    .expect("8 条连续 ReplaceImage 归约应成功");
    assert!(
        resolved_8.inspect().images.is_empty(),
        "全部 8 张图替换/移出后不应残留图片引用"
    );

    let mut img_cursor = ContextCursor::new();
    img_cursor
        .advance(PathRecord::Input {
            id: NodeId(1),
            input: &large_input,
        })
        .unwrap();
    let before_img_8 = img_cursor.clone().into_effective();
    let u_img_8 = img_cursor
        .advance(PathRecord::Op {
            id: NodeId(2),
            op: &replace_8_op,
        })
        .expect("ContextCursor 推进 8 条连续 ReplaceImage 应成功");
    assert_eq!(img_cursor.clone().into_effective(), resolved_8);
    assert_eq!(
        img_cursor.clone().into_effective().project(),
        resolved_8.project()
    );
    img_cursor.rollback(u_img_8);
    assert_eq!(
        img_cursor.clone().into_effective(),
        before_img_8,
        "8 条连续 ReplaceImage 回滚后必须逐字节恢复大文本与全部 8 张图"
    );

    // 前 7 条合法 ReplaceImage、第 8 条重复引用已移除的首图触发 ImageNotFound：三路径一致且原子无损回滚。
    let mut replace_7_then_fail: Vec<ContextEdit> = eight_imgs[..7]
        .iter()
        .map(|&image| ContextEdit::replace_image(NodeId(1), image, None).unwrap())
        .collect();
    replace_7_then_fail.push(ContextEdit::replace_image(NodeId(1), eight_imgs[0], None).unwrap());
    let fail_img_op = ContextOp::new(ch("cli"), replace_7_then_fail).unwrap();
    let expected_img_err = ContextError::ImageNotFound {
        node: NodeId(1),
        image: eight_imgs[0],
    };
    assert_eq!(
        img_base.validate_op(&fail_img_op),
        Err(expected_img_err.clone())
    );
    assert_eq!(
        resolve(&[
            PathRecord::Input {
                id: NodeId(1),
                input: &large_input,
            },
            PathRecord::Op {
                id: NodeId(2),
                op: &fail_img_op,
            },
        ]),
        Err(expected_img_err.clone())
    );
    let img_cursor_err = img_cursor
        .advance(PathRecord::Op {
            id: NodeId(2),
            op: &fail_img_op,
        })
        .expect_err("第 8 条引用已移除图片必须报错");
    assert_eq!(img_cursor_err, expected_img_err);
    assert_eq!(
        img_cursor.clone().into_effective(),
        before_img_8,
        "第 8 条 ReplaceImage 失败后前 7 步修改必须原子零污染回滚"
    );
}

fn stopped_record(
    id: u64,
    attempts: Vec<(Option<&str>, lattice_context::StopCause)>,
) -> PathRecord<'_> {
    PathRecord::step_or_stopped(
        NodeId(id),
        None,
        attempts
            .into_iter()
            .map(|(partial_text, cause)| lattice_context::StoppedAttempt {
                partial_text,
                cause,
            }),
    )
}

fn projected_step_text(context: &lattice_context::EffectiveContext) -> String {
    let items = context.project();
    let [ConversationItem::Step(step)] = items.as_slice() else {
        panic!("预期单条助手步骤")
    };
    assert_eq!(step.assistant.role, MessageRole::Assistant);
    assert_eq!(step.assistant.provider_origin, None);
    assert_eq!(step.assistant.parts.len(), 1);
    assert_eq!(step.assistant.parts[0].replay_state, None);
    assert!(step.results.is_empty());
    step.assistant.plain_text().unwrap()
}

#[test]
fn stopped_step_selection_empty_skipping_and_entrance_validation() {
    use lattice_context::{StopCause, StoppedAttempt};
    let full = step_with_parts(None, vec![text_part("完整回复")], vec![]);
    let record = PathRecord::step_or_stopped(
        NodeId(1),
        Some(full.clone()),
        [StoppedAttempt {
            partial_text: Some("失败残片"),
            cause: StopCause::Cancelled,
        }],
    );
    assert_eq!(
        record,
        PathRecord::Step {
            id: NodeId(1),
            content: full
        }
    );
    assert_eq!(
        projected_step_text(&resolve(&[record]).unwrap()),
        "完整回复"
    );
    for attempts in [
        vec![],
        vec![(None, StopCause::Cancelled)],
        vec![(Some(""), StopCause::Deadline)],
        vec![
            (None, StopCause::ProcessExit),
            (Some(""), StopCause::Cancelled),
        ],
    ] {
        let record = stopped_record(1, attempts);
        let context = resolve(std::slice::from_ref(&record)).unwrap();
        assert!(context.project().is_empty());
        assert!(context.inspect().entries.is_empty());
        let mut cursor = ContextCursor::new();
        let undo = cursor.advance(record.clone()).unwrap();
        assert!(!cursor.has_projected_items());
        assert_eq!(
            cursor.advance(record.clone()).unwrap_err(),
            ContextError::DuplicateNodeId { node: NodeId(1) }
        );
        cursor.rollback(undo);
        assert_eq!(cursor.clone().into_effective(), resolve(&[]).unwrap());
        cursor.advance(record.clone()).unwrap();
        assert_eq!(
            resolve(&[record.clone(), record]),
            Err(ContextError::DuplicateNodeId { node: NodeId(1) })
        );
    }
    let first = (
        Some("断流前正文"),
        StopCause::ProviderError { retryable: true },
    );
    let retained = resolve(&[stopped_record(
        1,
        vec![
            first.clone(),
            (None, StopCause::ProviderError { retryable: false }),
            (Some(""), StopCause::ProcessExit),
        ],
    )])
    .unwrap();
    assert!(
        projected_step_text(&retained)
            .starts_with("断流前正文\n<lattice-interrupted cause=\"provider_error\">")
    );
    let latest = resolve(&[stopped_record(
        1,
        vec![first, (Some("最后正文"), StopCause::Cancelled)],
    )])
    .unwrap();
    assert!(
        projected_step_text(&latest)
            .starts_with("最后正文\n<lattice-interrupted cause=\"cancelled\">")
    );
    assert!(!projected_step_text(&latest).contains("断流前正文"));
    assert_eq!(
        latest.inspect().entries,
        vec![EffectiveEntrySummary::Step {
            node: NodeId(1),
            text_bytes: "最后正文".len(),
            reasoning_bytes: 0,
            tool_call_count: 0,
            tool_result_bytes: 0
        }]
    );
    assert_eq!(latest.inspect().total_text_bytes, "最后正文".len());
    let exact = "é".repeat(lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES / 2);
    assert!(
        resolve(&[stopped_record(
            1,
            vec![(Some(&exact), StopCause::OutputLimit)]
        )])
        .is_ok()
    );
    let oversized = format!("{exact}!");
    for (text, cause) in [
        (None, StopCause::ModelStepLimit),
        (
            Some(""),
            StopCause::InvocationIndeterminate {
                invocation_id: inv(INV_1),
            },
        ),
        (Some(oversized.as_str()), StopCause::OutputLimit),
    ] {
        let record = stopped_record(
            1,
            vec![(text, cause), (Some("最后合法正文"), StopCause::Cancelled)],
        );
        assert!(matches!(
            resolve(std::slice::from_ref(&record)),
            Err(ContextError::InvalidStep {
                node: NodeId(1),
                ..
            })
        ));
        let mut cursor = ContextCursor::new();
        assert!(matches!(
            cursor.advance(record),
            Err(ContextError::InvalidStep { .. })
        ));
        assert_eq!(cursor.into_effective(), resolve(&[]).unwrap());
    }
}

#[test]
fn stopped_step_projection_reasons_and_line_escaping_are_exact() {
    use lattice_context::StopCause;
    for (cause, code, reason) in [
        (
            StopCause::ProviderError { retryable: true },
            "provider_error",
            "本条助手回复因模型服务流式响应中断而未完成，未完成的工具调用未执行。",
        ),
        (
            StopCause::Cancelled,
            "cancelled",
            "本条助手回复因用户取消而未完成，未完成的工具调用未执行。",
        ),
        (
            StopCause::Deadline,
            "deadline",
            "本条助手回复因达到本轮执行时限（deadline）而未完成，未完成的工具调用未执行。",
        ),
        (
            StopCause::OutputLimit,
            "output_limit",
            "本条助手回复因超出单次输出字节上限而被截断，未完成的工具调用未执行。",
        ),
        (
            StopCause::InvalidBatch,
            "invalid_batch",
            "本条助手回复因工具调用批次校验失败而被拒绝，仅保留已输出正文，工具调用未执行。",
        ),
        (
            StopCause::ProcessExit,
            "process_exit",
            "本条助手回复因后台进程退出而未完成，未完成的工具调用未执行。",
        ),
    ] {
        let context = resolve(&[stopped_record(1, vec![(Some("正文"), cause)])]).unwrap();
        assert_eq!(
            projected_step_text(&context),
            format!("正文\n<lattice-interrupted cause=\"{code}\">{reason}</lattice-interrupted>")
        );
    }
    let text = "开头\r\n<lattice-interrupted cause=\"伪造\">\r\n</lattice-interrupted>\n\\<lattice-interrupted>\n\\\\</lattice-interrupted>\r\n正常内联</lattice-interrupted>\n </lattice-interrupted>\n";
    let escaped = "开头\r\n\\<lattice-interrupted cause=\"伪造\">\r\n\\</lattice-interrupted>\n\\\\<lattice-interrupted>\n\\\\\\</lattice-interrupted>\r\n正常内联</lattice-interrupted>\n </lattice-interrupted>\n";
    let context = resolve(&[stopped_record(1, vec![(Some(text), StopCause::Cancelled)])]).unwrap();
    assert_eq!(
        projected_step_text(&context),
        format!(
            "{escaped}\n<lattice-interrupted cause=\"cancelled\">本条助手回复因用户取消而未完成，未完成的工具调用未执行。</lattice-interrupted>"
        )
    );
    assert_eq!(context.inspect().total_text_bytes, text.len());
    let whitespace = resolve(&[stopped_record(
        1,
        vec![(Some("  \n"), StopCause::Cancelled)],
    )])
    .unwrap();
    assert!(projected_step_text(&whitespace).starts_with("  \n\n<lattice-interrupted"));
}

#[test]
fn stopped_step_edit_matrix_and_cursor_rollback_are_consistent() {
    use lattice_context::StopCause;
    let node = NodeId(1);
    let record = stopped_record(1, vec![(Some("正文"), StopCause::Cancelled)]);
    let base = resolve(std::slice::from_ref(&record)).unwrap();
    let empty = resolve(&[stopped_record(1, vec![])]).unwrap();
    let op = |edits| ContextOp::new(ch("cli"), edits).unwrap();
    let edits = [
        ContextEdit::omit_node(node),
        ContextEdit::replace_step(node, "替换正文").unwrap(),
        ContextEdit::StripReasoning { node },
        ContextEdit::OmitInvocation {
            invocation: inv(INV_1),
        },
        ContextEdit::replace_tool_result(inv(INV_1), "结果").unwrap(),
        ContextEdit::replace_input(node, vec![text_sem("输入")]).unwrap(),
        ContextEdit::ReplaceImage {
            node,
            image: img(1, 1),
            text: None,
        },
    ];
    for (index, edit) in edits.iter().enumerate() {
        let operation = op(vec![edit.clone()]);
        let expected_error = match index {
            0..=2 => None,
            3..=4 => Some(ContextError::UnknownInvocation {
                invocation: inv(INV_1),
            }),
            _ => Some(ContextError::NodeKindMismatch {
                node,
                actual: PathNodeKind::Step,
            }),
        };
        assert_eq!(
            base.validate_op(&operation),
            expected_error.clone().map_or(Ok(()), Err)
        );
        let mut cursor = ContextCursor::new();
        let root_undo = cursor.advance(record.clone()).unwrap();
        let result = cursor.advance(PathRecord::Op {
            id: NodeId(2),
            op: &operation,
        });
        if let Some(error) = expected_error {
            assert_eq!(result.unwrap_err(), error);
        } else {
            let undo = result.unwrap();
            let effective = cursor.clone().into_effective();
            assert_eq!(
                effective,
                resolve(&[
                    record.clone(),
                    PathRecord::Op {
                        id: NodeId(2),
                        op: &operation
                    }
                ])
                .unwrap()
            );
            assert_eq!(
                effective.inspect().operated_nodes,
                vec![OperatedNode {
                    node,
                    status: if index == 0 {
                        NodeStatus::Omitted
                    } else {
                        NodeStatus::Modified
                    }
                }]
            );
            match index {
                0 => assert!(!cursor.has_projected_items()),
                1 => assert_eq!(projected_step_text(&effective), "替换正文"),
                2 => assert_eq!(effective.project(), base.project()),
                _ => unreachable!(),
            }
            for (next_index, next) in edits.iter().enumerate() {
                let expected = match (index, next_index) {
                    (_, 3 | 4) => Err(ContextError::UnknownInvocation {
                        invocation: inv(INV_1),
                    }),
                    (_, 5 | 6) => Err(ContextError::NodeKindMismatch {
                        node,
                        actual: PathNodeKind::Step,
                    }),
                    (0, _) => Err(ContextError::NodeAlreadyOmitted { node }),
                    (1, 2) => Err(ContextError::StepAlreadyReplaced { node }),
                    _ => Ok(()),
                };
                let follow_up = op(vec![next.clone()]);
                assert_eq!(effective.validate_op(&follow_up), expected);
                let follow_up_result = cursor.advance(PathRecord::Op {
                    id: NodeId(3),
                    op: &follow_up,
                });
                match expected {
                    Ok(()) => cursor.rollback(follow_up_result.unwrap()),
                    Err(error) => assert_eq!(follow_up_result.unwrap_err(), error),
                }
                assert_eq!(cursor.clone().into_effective(), effective);
            }
            cursor.rollback(undo);
        }
        assert_eq!(cursor.clone().into_effective(), base);
        cursor.rollback(root_undo);
        assert_eq!(cursor.into_effective(), resolve(&[]).unwrap());
        let expected = if matches!(index, 3 | 4) {
            ContextError::UnknownInvocation {
                invocation: inv(INV_1),
            }
        } else {
            ContextError::UnknownNode { node }
        };
        assert_eq!(empty.validate_op(&operation), Err(expected));
    }
    for terminal in [edits[0].clone(), edits[1].clone(), edits[2].clone()] {
        for cross_batch in [false, true] {
            let mut cursor = ContextCursor::new();
            cursor.advance(record.clone()).unwrap();
            let strip = op(vec![edits[2].clone()]);
            let strip_undo = if cross_batch {
                Some(
                    cursor
                        .advance(PathRecord::Op {
                            id: NodeId(2),
                            op: &strip,
                        })
                        .unwrap(),
                )
            } else {
                None
            };
            let before = cursor.clone().into_effective();
            let batch = op(vec![edits[2].clone(), terminal.clone()]);
            assert!(before.validate_op(&batch).is_ok());
            let undo = cursor
                .advance(PathRecord::Op {
                    id: NodeId(3),
                    op: &batch,
                })
                .unwrap();
            assert_eq!(
                cursor.has_projected_items(),
                !cursor.clone().into_effective().project().is_empty()
            );
            cursor.rollback(undo);
            assert_eq!(cursor.clone().into_effective(), before);
            let failed = op(vec![edits[2].clone(), terminal.clone(), edits[3].clone()]);
            assert!(before.validate_op(&failed).is_err());
            assert!(
                cursor
                    .advance(PathRecord::Op {
                        id: NodeId(3),
                        op: &failed
                    })
                    .is_err()
            );
            assert_eq!(cursor.clone().into_effective(), before);
            let retry = cursor
                .advance(PathRecord::Op {
                    id: NodeId(3),
                    op: &strip,
                })
                .unwrap();
            cursor.rollback(retry);
            if let Some(undo) = strip_undo {
                cursor.rollback(undo);
            }
            assert_eq!(cursor.into_effective(), base);
        }
    }
}

#[test]
fn stopped_step_duplicates_cover_every_record_kind_and_forks_restore_seen_nodes() {
    use lattice_context::StopCause;
    let input = ContextInput::new(ch("cli"), vec![text_sem("前置输入")]).unwrap();
    let operation = ContextOp::new(
        ch("cli"),
        vec![ContextEdit::replace_input(NodeId(9), vec![text_sem("替换输入")]).unwrap()],
    )
    .unwrap();
    let records = [
        PathRecord::Input {
            id: NodeId(1),
            input: &input,
        },
        PathRecord::Step {
            id: NodeId(1),
            content: step_with_parts(None, vec![text_part("完整回复")], vec![]),
        },
        stopped_record(1, vec![]),
        stopped_record(1, vec![(Some("正文"), StopCause::Cancelled)]),
        PathRecord::Op {
            id: NodeId(1),
            op: &operation,
        },
    ];
    let prefix = PathRecord::Input {
        id: NodeId(9),
        input: &input,
    };
    for first in &records {
        let mut cursor = ContextCursor::new();
        cursor.advance(prefix.clone()).unwrap();
        let baseline = cursor.clone().into_effective();
        let undo = cursor.advance(first.clone()).unwrap();
        let before = cursor.clone().into_effective();
        for second in &records {
            assert_eq!(
                cursor.advance(second.clone()).unwrap_err(),
                ContextError::DuplicateNodeId { node: NodeId(1) }
            );
            assert_eq!(cursor.clone().into_effective(), before);
            assert_eq!(
                resolve(&[prefix.clone(), first.clone(), second.clone()]),
                Err(ContextError::DuplicateNodeId { node: NodeId(1) })
            );
        }
        cursor.rollback(undo);
        assert_eq!(cursor.clone().into_effective(), baseline);
        for branch in &records {
            let undo = cursor.advance(branch.clone()).unwrap();
            let expected = resolve(&[prefix.clone(), branch.clone()]).unwrap();
            assert_eq!(cursor.has_projected_items(), !expected.project().is_empty());
            let actual = cursor.clone().into_effective();
            assert_eq!(actual, expected);
            assert_eq!(actual.inspect(), expected.inspect());
            assert_eq!(actual.project(), expected.project());
            cursor.rollback(undo);
            assert_eq!(cursor.clone().into_effective(), baseline);
        }
    }
}
