// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Deterministic stub LLM implementation
//!
//! Provides fake streaming responses that require no credentials, HTTP clients,
//! or real model routing. Output is derived deterministically from the user prompt.

use lattice_conversation::{MessageRole, MessageSemantic};

use crate::reply::{PartDelta, PartKind, ProtocolEvent};
use crate::types::{ChatRequest, LlmEvent};
use futures::stream::{self, Stream};
use std::pin::Pin;
use thiserror::Error;

/// Errors that can occur during LLM operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LlmError {
    #[error("credential error: {message}")]
    Credential { message: String },

    #[error("configuration error: {message}")]
    Config { message: String },

    #[error("DNS error: {message}")]
    Dns { message: String },

    #[error("transport error: {message}")]
    Transport { message: String, retryable: bool },

    #[error("HTTP request timed out: {message}")]
    Timeout { message: String },

    /// 非 2xx 响应。`message` 是已有界的一行诊断，如 `HTTP 429 rate_limit_exceeded: …`。
    #[error("{message}")]
    ProviderHttp {
        status_code: u16,
        message: String,
        retryable: bool,
        /// provider 通过 `retry-after`/`retry-after-ms` 给出的建议等待。
        retry_after: Option<std::time::Duration>,
    },

    #[error("HTTP response read error: {message}")]
    StreamRead { message: String },

    #[error("protocol limit exceeded: {message}")]
    ProtocolLimit { message: String },

    #[error("{message}")]
    RequestBudgetExceeded { message: String },

    /// 请求含目标模型明确不支持的输入模态（例如向纯文本模型发送图片），属于配置类拒绝，不可重试。
    #[error("{message}")]
    UnsupportedInput { message: String },

    #[error("provider projection error: {0}")]
    Projection(#[from] crate::protocol::projection::ProjectionError),

    #[error("{0}")]
    Other(String),
}

impl LlmError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Credential { .. } => "credential",
            Self::Config { .. } => "config",
            Self::Dns { .. } => "dns",
            Self::Transport { .. } => "transport",
            Self::Timeout { .. } => "timeout",
            Self::ProviderHttp { .. } => "provider_http",
            Self::StreamRead { .. } => "stream_read",
            Self::ProtocolLimit { .. } => "protocol_limit",
            Self::RequestBudgetExceeded { .. } => "request_budget",
            Self::UnsupportedInput { .. } => "unsupported_input",
            Self::Projection(_) => "projection",
            Self::Other(_) => "other",
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::Transport { retryable, .. } | Self::ProviderHttp { retryable, .. } => *retryable,
            Self::Timeout { .. } => true,
            _ => false,
        }
    }

    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::ProviderHttp { status_code, .. } => Some(*status_code),
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            Self::ProviderHttp { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

pub type LlmStream = Pin<Box<dyn Stream<Item = LlmEvent> + Send>>;

fn native_text(
    message: &lattice_conversation::NativeMessage<lattice_conversation::BoundToolCall>,
) -> String {
    message
        .parts
        .iter()
        .filter_map(|part| match &part.semantic {
            MessageSemantic::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
/// A deterministic stub LLM that returns fake chat and stream responses.
#[derive(Clone, Debug, Default)]
pub struct StubLlm;

impl StubLlm {
    pub fn new() -> Self {
        Self
    }

    /// Return a fake streaming response as a boxed stream of [`LlmEvent`] values.
    pub fn stream(&self, request: ChatRequest) -> Result<LlmStream, LlmError> {
        let last_user_msg = request
            .messages
            .iter()
            .rev()
            .find_map(|item| match item {
                lattice_conversation::ConversationItem::Message(message)
                    if message.role == MessageRole::User =>
                {
                    Some(native_text(message))
                }
                _ => None,
            })
            .unwrap_or_default();

        let token_content = if last_user_msg.is_empty() {
            "stub response".to_string()
        } else {
            format!("stub response: {}", last_user_msg)
        };

        let events = vec![
            ProtocolEvent::Part(PartDelta::Begin {
                index: 0,
                kind: PartKind::Text,
            }),
            ProtocolEvent::Part(PartDelta::Text {
                index: 0,
                delta: token_content,
            }),
            ProtocolEvent::Part(PartDelta::End { index: 0 }),
            ProtocolEvent::Done {
                finish_reason: lattice_conversation::FinishReason::stop(),
            },
        ];
        Ok(crate::reply_stream::assemble_reply_stream(
            None,
            Box::pin(stream::iter(events)),
            crate::StreamControl::default(),
        ))
    }
}
