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
                history: vec![],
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
                history: vec![],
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
        assert!(
            matches!(result, ModelStepAttempt::Stopped { cause: ModelStopCause::ProviderError { retryable: actual }, diagnostic, .. } if actual == retryable && diagnostic.provider_error.as_deref() == Some("already redacted"))
        );
    }
}

fn request() -> lattice_agent::ModelStepRequest {
    lattice_agent::ModelStepRequest {
        effort: None,
        system_prompt: None,
        history: vec![],
        model: lattice_conversation::ModelId::parse("test-model").unwrap(),
        provider: lattice_conversation::ProviderId::parse("test").unwrap(),
        tools: vec![],
        cancel: None,
        deadline: None,
        session_id: None,
    }
}

fn mixed_partial_events() -> Vec<ScriptEvent> {
    vec![
        token("甲"),
        ScriptEvent::Reasoning {
            content: "推理".into(),
        },
        ScriptEvent::ToolMetadata {
            index: 9,
            provider_call_id: Some("调用碎片".into()),
            name: "工具碎片".into(),
        },
        ScriptEvent::ToolArguments {
            index: 9,
            arguments_delta: "{\"参数\":".into(),
        },
        token("乙  \n"),
    ]
}

#[tokio::test]
async fn stopped_attempts_keep_only_live_text_and_reports() {
    use lattice_agent::{ModelStepAttempt, ModelStepDriver, ModelStepEvent, ModelStopCause};
    use lattice_conversation::{
        FinishReason, MAX_REASONING_CONTENT_BYTES, TokenUsage, UsageCompleteness,
    };
    use std::sync::Arc;
    for (tail, cause, usage) in [
        (
            vec![],
            ModelStopCause::ProviderError { retryable: true },
            None,
        ),
        (
            vec![ScriptEvent::Failure {
                failure: lattice_llm::ProviderFailure {
                    message: "服务中断".into(),
                    retryable: false,
                },
            }],
            ModelStopCause::ProviderError { retryable: false },
            None,
        ),
        (
            vec![ScriptEvent::Done {
                finish_reason: FinishReason::tool_calls(),
                usage: Some(TokenUsage {
                    input: Some(3),
                    output: Some(4),
                    ..Default::default()
                }),
            }],
            ModelStopCause::InvalidBatch,
            Some(TokenUsage {
                input: Some(3),
                output: Some(4),
                ..Default::default()
            }),
        ),
        (
            vec![ScriptEvent::Reasoning {
                content: "r".repeat(MAX_REASONING_CONTENT_BYTES + 1),
            }],
            ModelStopCause::OutputLimit,
            None,
        ),
    ] {
        let mut events = mixed_partial_events();
        events.extend(tail);
        let client = FakeStreamingLlmClient::builder()
            .push_events(events)
            .build();
        let mut text = String::new();
        let mut reasoning = String::new();
        let attempt = ModelStepDriver::new(Arc::new(client), Arc::new(lattice_llm::NoImages))
            .run(
                &request(),
                Some(&mut |event| match event {
                    ModelStepEvent::TokenDelta { content } => text.push_str(&content),
                    ModelStepEvent::ReasoningDelta { content } => reasoning.push_str(&content),
                    _ => {}
                }),
            )
            .await
            .unwrap();
        let ModelStepAttempt::Stopped {
            partial_text,
            cause: actual,
            usage: actual_usage,
            usage_kind,
            cost,
            diagnostic,
        } = attempt
        else {
            panic!("预期停止尝试")
        };
        assert_eq!(text, "甲乙  \n");
        assert_eq!(reasoning, "推理");
        assert_eq!(partial_text.as_deref(), Some(text.as_str()));
        assert_eq!(actual, cause);
        assert_eq!(actual_usage, usage);
        assert_eq!(usage_kind, UsageCompleteness::Partial);
        assert_eq!(cost, None);
        match cause {
            ModelStopCause::InvalidBatch => assert!(diagnostic.invalid_batch.is_some()),
            ModelStopCause::ProviderError { retryable: false } => {
                assert_eq!(diagnostic.provider_error.as_deref(), Some("服务中断"))
            }
            ModelStopCause::ProviderError { retryable: true } => {
                assert!(diagnostic.provider_error.is_some())
            }
            _ => assert_eq!(diagnostic, Default::default()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn gated_stream_cancellation_and_deadline_keep_the_same_partial_text() {
    use futures::{StreamExt, stream};
    use lattice_agent::{ModelStepAttempt, ModelStepDriver, ModelStepEvent, ModelStopCause};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;
    for deadline in [false, true] {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut request = request();
        request.cancel = Some(cancel.clone());
        request.deadline = deadline.then(|| tokio::time::Instant::now() + Duration::from_secs(1));
        let events = stream::iter(mixed_partial_events()).chain(stream::pending());
        let client = FakeStreamingLlmClient::builder()
            .push_event_stream(Box::pin(events))
            .build();
        let driver = ModelStepDriver::new(Arc::new(client), Arc::new(lattice_llm::NoImages));
        let mut text = String::new();
        let mut observer = |event| {
            if let ModelStepEvent::TokenDelta { content } = event {
                text.push_str(&content);
            }
        };
        let attempt = {
            let run = driver.run(&request, Some(&mut observer));
            tokio::pin!(run);
            assert!(futures::poll!(&mut run).is_pending());
            if !deadline {
                cancel.store(true, Ordering::Release);
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::time::timeout(Duration::from_secs(2), run)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(text, "甲乙  \n");
        let ModelStepAttempt::Stopped {
            partial_text,
            cause,
            ..
        } = attempt
        else {
            panic!("门控流应停止")
        };
        assert_eq!(partial_text, Some(text));
        assert_eq!(
            cause,
            if deadline {
                ModelStopCause::Deadline
            } else {
                ModelStopCause::Cancelled
            }
        );
    }
}
