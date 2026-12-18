// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 上下文交换协议的线格式、目录校验与回执裁剪。

use std::fmt;

pub mod act;
mod decl;
mod digest;
mod environment;
mod frame;
mod message;
mod node;
mod receipt;
#[cfg(test)]
mod wire_shape;

pub use decl::{
    FieldDecl, OpDecl, ParamDecl, RecordDecl, ReturnType, SkillEntry, Ty, is_starlark_identifier,
};
pub use digest::{CatalogDigest, catalog_digest};
pub use environment::{
    EffectKind, EnvironmentSummary, Handle, Mode, Seam, SeamDirection, SeamPolicy,
};
pub use frame::{Frame, FrameError, decode_frame_body, decode_frame_len, read_frame, write_frame};
pub use message::{
    CXP_VERSION, CallId, Capabilities, Catalog, DescribeOk, ExecuteOutcome, MAX_OUTPUT_LIMIT,
    OutcomeKind, ProtocolVersion, ReceiptLookup, RejectCode, Request, Response, ToolError,
};
pub use node::{MAX_NODE_NAMES, NodeName, RESERVED_NODE_NAMES, node_socket_path, parse_node_names};
pub use receipt::{Change, EffectEntry, Receipt, ReceiptOutcome, ReceiptSummary, Residue};

/// 构造或解析协议值时的校验错误。诊断文本用于向调用方说明拒绝原因。
#[derive(Debug, PartialEq, Eq)]
pub struct ValidationError(String);

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationError {}
