// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

#![cfg(feature = "test-utils")]

use lattice_agent::testing::FakeStreamingLlmClient;
use lattice_llm::testing::ScriptEvent;

#[tokio::test]
async fn fake_stream_preserves_part_order_and_matches_its_live_projection() {
    use lattice_agent::{ModelStepAttempt, ModelStepDriver, ModelStepEvent, ModelStepRequest};
    use lattice_conversation::MessageSemantic;
    use std::sync::Arc;
    let client = FakeStreamingLlmClient::builder()
        .push_events(vec![
            ScriptEvent::Text {
                content: "A".into(),
            },
            ScriptEvent::Reasoning {
                content: "R".into(),
            },
            ScriptEvent::ToolArguments {
                index: 9,
                arguments_delta: "{\"a\":".into(),
            },
            ScriptEvent::Text {
                content: "B".into(),
            },
            ScriptEvent::ToolMetadata {
                index: 2,
                name: "second".into(),
                provider_call_id: None,
            },
            ScriptEvent::ToolArguments {
                index: 2,
                arguments_delta: "{}".into(),
            },
            ScriptEvent::ToolMetadata {
                index: 9,
                name: "first".into(),
                provider_call_id: Some("real-9".into()),
            },
            ScriptEvent::ToolArguments {
                index: 9,
                arguments_delta: "1}".into(),
            },
            ScriptEvent::Done {
                finish_reason: lattice_conversation::FinishReason::tool_calls(),
                usage: None,
            },
        ])
        .build();
    let mut live = Vec::new();
    let attempt = ModelStepDriver::new(Arc::new(client), Arc::new(lattice_llm::NoImages))
        .run(
            &ModelStepRequest {
                effort: None,
                system_prompt: None,
                history: lattice_conversation::RequestHistory::first_step(vec![
                    lattice_conversation::ConversationItem::Message(
                        lattice_conversation::NativeMessage::new(
                            lattice_conversation::MessageRole::User,
                            None,
                            vec![lattice_conversation::MessagePart::semantic_only(
                                lattice_conversation::MessageSemantic::Text {
                                    text: "测试输入".into(),
                                },
                            )],
                        ),
                    ),
                ])
                .expect("测试历史应以用户消息结尾"),
                model: lattice_conversation::ModelId::parse("test-model").unwrap(),
                provider: lattice_conversation::ProviderId::parse("test").unwrap(),
                tools: vec![],
                cancel: None,
                deadline: None,
                session_id: None,
            },
            Some(&mut |event| match event {
                ModelStepEvent::TokenDelta { content } => live.push(format!("T:{content}")),
                ModelStepEvent::ReasoningDelta { content } => live.push(format!("R:{content}")),
                ModelStepEvent::Opened { .. } => {}
            }),
        )
        .await
        .unwrap();
    let ModelStepAttempt::Complete {
        message,
        finish_reason,
        ..
    } = attempt
    else {
        panic!("预期完整回复");
    };
    assert_eq!(
        finish_reason,
        lattice_conversation::FinishReason::tool_calls()
    );
    let labels: Vec<_> = message
        .parts
        .iter()
        .map(|part| match &part.semantic {
            MessageSemantic::Text { text } => format!("T:{text}"),
            MessageSemantic::Reasoning { text } => format!("R:{text}"),
            MessageSemantic::ToolCall { call } => format!("C:{}", call.name),
            MessageSemantic::Image { .. } => panic!("助手回复不应包含图片片段"),
        })
        .collect();
    assert_eq!(labels, ["T:A", "R:R", "C:first", "T:B", "C:second"]);
    assert_eq!(live, ["T:A", "R:R", "T:B"]);
}

fn token(content: &str) -> ScriptEvent {
    ScriptEvent::Text {
        content: content.to_string(),
    }
}

#[tokio::test]
async fn typed_stream_failure_after_delta_preserves_retryability() {
    use lattice_agent::{ModelStepAttempt, ModelStepDriver, ModelStepRequest, ModelStopCause};
    for retryable in [false, true] {
        let client = FakeStreamingLlmClient::builder()
            .push_events(vec![
                token("partial"),
                ScriptEvent::Failure {
                    failure: lattice_llm::ProviderFailure {
                        message: "already redacted".into(),
                        retryable,
                    },
                },
            ])
            .build();
        let result = ModelStepDriver::new(
            std::sync::Arc::new(client),
            std::sync::Arc::new(lattice_llm::NoImages),
        )
        .run(
            &ModelStepRequest {
                effort: None,
                system_prompt: None,
                history: lattice_conversation::RequestHistory::first_step(vec![
                    lattice_conversation::ConversationItem::Message(
                        lattice_conversation::NativeMessage::new(
                            lattice_conversation::MessageRole::User,
                            None,
                            vec![lattice_conversation::MessagePart::semantic_only(
                                lattice_conversation::MessageSemantic::Text {
                                    text: "测试输入".into(),
                                },
                            )],
                        ),
                    ),
                ])
                .expect("测试历史应以用户消息结尾"),
                model: lattice_conversation::ModelId::parse("test-model").unwrap(),
                provider: lattice_conversation::ProviderId::parse("test").unwrap(),
                tools: vec![],
                cancel: None,
                deadline: None,
                session_id: None,
            },
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            ModelStepAttempt::Stopped {
                cause: ModelStopCause::ProviderError { retryable: actual },
                partial_text,
                diagnostic,
                ..
            } if actual == retryable
                && partial_text.as_deref() == Some("partial")
                && diagnostic.provider_error.as_deref() == Some("already redacted")
        ));
    }
}
