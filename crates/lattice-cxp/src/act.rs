// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 脚本管道共用帧编解码，消息独立于 CXP 版本。

use crate::{FrameError, Handle, NodeName, OpDecl, RecordDecl, SkillEntry, ToolError, frame};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::io::{Read, Write};

/// 脚本进程超出内存上限时的退出码。
pub const MEMORY_LIMIT_EXIT_CODE: i32 = 20;

/// 查询脚本进程构建身份的参数。
pub const BUILD_ID_ARG: &str = "--build-id";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActMount {
    pub name: NodeName,
    pub handles: Vec<Handle>,
    pub ops: Vec<OpDecl>,
    pub records: Vec<RecordDecl>,
    pub skills: Vec<SkillEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActCommand {
    Describe {
        mounts: Vec<ActMount>,
    },
    Run {
        script: String,
        mounts: Vec<ActMount>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActDescription {
    Description { text: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActRunOutput {
    Call {
        mount: NodeName,
        handle: String,
        method: String,
        arguments: Value,
    },
    Done {
        outcome: ActOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActCallReply {
    Result { value: Value },
    Error { error: ToolError },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ActOutcome {
    Succeeded { content: ActContent },
    Failed { error: ToolError },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActContent {
    pub value: Value,
    pub printed: String,
}

pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>, FrameError> {
    frame::read_payload(reader, frame::decode_payload)
}

pub fn write_message<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<(), FrameError> {
    frame::write_payload(writer, message)
}
