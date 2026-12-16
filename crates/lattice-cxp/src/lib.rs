// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 上下文交换协议的线格式、目录校验与回执裁剪。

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
pub use digest::{CatalogDigest, CatalogDigestError, catalog_digest};
pub use environment::{
    EffectKind, EnvironmentError, EnvironmentSummary, Handle, Mode, Seam, SeamDirection, SeamPolicy,
};
pub use frame::{Frame, FrameError, read_frame, write_frame};
pub use message::{
    CXP_VERSION, CallId, Capabilities, DescribeError, DescribeOk, ExecuteOutcome, MAX_OUTPUT_LIMIT,
    OutcomeKind, ProtocolVersion, ReceiptLookup, RejectCode, Request, Response, ToolError,
};
pub use node::{NodeName, NodeNameError, RESERVED_NODE_NAMES, node_socket_path};
pub use receipt::{
    Change, EffectEntry, EffectEntryError, Receipt, ReceiptOutcome, ReceiptSummary, Residue,
};
