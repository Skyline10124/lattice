// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 网关和协议测试共用的纯文本请求夹具。

use crate::{ChatRequest, ModelTarget};
use lattice_conversation::{
    ConversationItem, MessagePart, MessageRole, MessageSemantic, NativeMessage, RequestHistory,
};

pub(crate) fn user_message(text: &str) -> ConversationItem {
    ConversationItem::Message(NativeMessage::new(
        MessageRole::User,
        None,
        vec![MessagePart::semantic_only(MessageSemantic::Text {
            text: text.into(),
        })],
    ))
}

pub(crate) fn first_step(text: &str) -> RequestHistory {
    RequestHistory::first_step(vec![user_message(text)]).expect("测试历史应以用户消息结尾")
}

pub(crate) fn chat_request(target: ModelTarget) -> ChatRequest {
    ChatRequest::new(first_step("测试输入"), target)
}
