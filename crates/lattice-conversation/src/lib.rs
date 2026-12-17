// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Provider-neutral, data-only conversation contract (ADR 0005 §7).
//!
//! This crate owns:
//!
//! - ordered [`NativeMessage`] / [`MessagePart`] values with the
//!   [`UnboundToolCall`] / [`BoundToolCall`] typestates;
//! - the provider-neutral Tool result closure ([`ToolResultOutcome`]);
//! - per-attempt usage and interruption/rejection records ([`attempt`]);
//! - provider origin and bounded part-local opaque replay state;
//! - 结构化 Step 与其调用结果，以及 provider-neutral 对话历史；
//! - 身份类型（[`SessionId`]、[`TurnId`]、[`InvocationId`]、[`NodeId`]）、结构地址
//!   （[`ModelMessageAddress`]、[`ToolCallAddress`]、[`ModelAttemptKey`]）、
//!   规范 JSON（[`canonical_json`]）与参数摘要（[`arguments_digest`]）。
//!
//! 本 crate 仅依赖中立的数据序列化、摘要与错误库，不持有文件系统、存储、锁、
//! 运行时、provider HTTP 客户端或 ID 生成器。

mod address;
pub mod attempt;
mod canonical;
mod digest;
pub mod effort;
mod finish_reason;
mod hex_digest;
pub mod history;
mod identity;
mod image;
mod input_modality;
pub mod limits;
pub mod message;
pub mod model_selection;
pub mod outcome;
pub mod result;
mod stop_cause;
mod subcall;
pub mod tool_call;
pub mod tool_error;
pub mod usage;
mod user_input;

pub use address::{ModelAttemptKey, ModelMessageAddress, ToolCallAddress};
pub use attempt::{AttemptInterruption, AttemptRejection};
pub use canonical::canonical_json;
pub use digest::arguments_digest;
pub use effort::{Effort, ParseEffortError};
pub use finish_reason::{
    FinishReason, FinishReasonError, FinishReasonKind, MAX_FINISH_REASON_RAW_BYTES,
};
pub use history::{
    CompletedToolStep, ConversationItem, ConversationItemRef, RequestHistory, RequestHistoryError,
    RequestTail, UserMessage,
};
pub use identity::{IdParseError, InvocationId, NodeId, SessionId, TurnId};
pub use image::{
    ImageBytesError, ImageMediaType, ImagePlacementError, ImageRef, ImageRefHasher,
    validate_image_placement,
};
pub use input_modality::InputModality;
pub use limits::{
    AttemptAssembly, LimitKind, MAX_ASSISTANT_CONTENT_BYTES, MAX_IMAGE_BYTES,
    MAX_MODEL_ATTEMPT_BYTES, MAX_REASONING_CONTENT_BYTES, MAX_TOOL_CALL_ARGUMENTS_BYTES,
    MAX_TOOL_CALLS_PER_BATCH, MAX_USER_IMAGE_TOTAL_BYTES, MAX_USER_IMAGES_PER_TURN,
    MAX_USER_TEXT_BYTES, validate_assistant_bounds,
};
pub use message::{
    MAX_OPAQUE_REPLAY_STATE_BYTES, MessagePart, MessageRole, MessageSemantic, NativeMessage,
    OpaqueProviderState, OpaqueReplayStateError, Protocol, ReplayOrigin, ToolCallState,
};
pub use model_selection::{
    MAX_MODEL_ID_BYTES, MAX_PROVIDER_ID_BYTES, ModelId, ModelIdError, ModelRef, ModelRefError,
    ProviderId, ProviderIdError,
};
pub use outcome::{ToolOutcome, ToolResultOutcome};
pub use result::{
    IndeterminateCause, MAX_TOOL_CONTENT_BYTES, ResultPayload, StepContent, StepPairingError,
    StoredToolResult, SuccessContent, project_tool_result, tool_content_digest,
    validate_step_pairing,
};
pub use stop_cause::StopCause;
pub use subcall::{
    IncompleteReason, SubcallChange, SubcallDispatch, SubcallEffect, SubcallEffects,
    SubcallOutcome, SubcallRecord, SubcallStage,
};
pub use tool_call::{
    ArgumentsDigestMismatch, BoundToolCall, RawToolCall, ToolCallValidation, UnboundToolCall,
    validate_tool_call_batch,
};
pub use tool_error::{ToolError, bound_tool_error_message};
pub use usage::{
    CostEstimate, CostSummary, TokenSummary, TokenUsage, UsageCompleteness, UsageSummary,
};
pub use user_input::{UserInputError, normalize_user_message};
