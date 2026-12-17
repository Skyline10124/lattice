// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::binding::{BindingIdentity, InvocationBinding};
use super::hex_digest;
pub use crate::model::{
    AgentName, CallerTimeZone, CallerTimeZoneSource, IanaTimeZone, InputTimeZone, ProjectPath,
    ProjectPathError, RetryPolicy, TurnTimeout, project_input_time,
};
use lattice_conversation::{
    BoundToolCall, InvocationId, ModelAttemptKey, ModelId, ModelMessageAddress, NativeMessage,
    ProviderId, SessionId, TokenUsage, ToolCallAddress, ToolCallValidation, ToolResultOutcome,
    TurnId, UnboundToolCall,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use super::config::{
    FrozenTurnConfig, MAX_CATALOG_SNAPSHOT_BYTES, MAX_MODEL_ATTEMPTS, MAX_MODEL_STEPS,
    MAX_TURN_TIMEOUT_SECS, StoredTurnConfig, ToolCatalogEntry, ToolCatalogSnapshot,
    TurnExecutionLimits,
};
pub use lattice_context::{
    Channel, ChannelError, ContextEdit, ContextError, ContextInput, ContextInspection, ContextOp,
    ContextText, EffectiveContext, EffectiveEntrySummary, EmptyContextOpError,
    InvalidUserMessageError, MAX_CHANNEL_BYTES, NodeStatus, NormalizedUserMessage, OperatedNode,
    PathNodeKind, PathRecord, TextBoundError, TimeZoneSource, ToolResultText,
};
pub use lattice_conversation::MAX_TOOL_CONTENT_BYTES;
pub type ConfigDigest = [u8; 32];
pub type Timestamp = chrono::DateTime<chrono::Utc>;
pub type Result<T> = std::result::Result<T, StoreError>;
pub const MAX_PROVIDER_ERROR_CHARS: usize = 2048;

macro_rules! redacted_debug { ($($ty:ty),+ $(,)?) => {$ (
    impl std::fmt::Debug for $ty { fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str(concat!(stringify!($ty), " { … }")) } }
)+}; }

pub use lattice_conversation::NodeId;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepKey {
    pub turn_id: TurnId,
    pub ordinal: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRef {
    pub session_id: SessionId,
    pub node: NodeId,
}

/// 挂载在每轮 `Step 0` 上的轮次冻结元数据（ADR 0014 第 5 节）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnStartMeta {
    pub accepted_at: Timestamp,
    pub trigger_channel: Channel,
    pub input_nodes: Vec<NodeId>,
    pub agent_name: AgentName,
    pub model: ModelId,
    pub provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<lattice_conversation::Effort>,
    pub limits: TurnExecutionLimits,
    #[serde(with = "hex_digest")]
    pub config_digest: ConfigDigest,
}

// 保持公开枚举变体平铺结构与存储/协议合同一致，避免无谓装箱。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Node {
    Root,
    Input {
        parent: NodeId,
        accepted_at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<InputTimeZone>,
        input: ContextInput,
    },
    ContextOp {
        parent: NodeId,
        accepted_at: Timestamp,
        op: ContextOp,
    },
    Step {
        parent: NodeId,
        turn_id: TurnId,
        step_ordinal: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_start: Option<TurnStartMeta>,
        progress: StepProgress,
        attempts: Vec<AttemptRecord>,
        reply: Option<NativeMessage<BoundToolCall>>,
        slots: Vec<InvocationSlot>,
        updated_at: Timestamp,
    },
}
impl Node {
    pub fn parent(&self) -> Option<NodeId> {
        match self {
            Self::Root => None,
            Self::Input { parent, .. }
            | Self::ContextOp { parent, .. }
            | Self::Step { parent, .. } => Some(*parent),
        }
    }
    pub fn turn_id(&self) -> Option<TurnId> {
        match self {
            Self::Step { turn_id, .. } => Some(*turn_id),
            Self::Root | Self::Input { .. } | Self::ContextOp { .. } => None,
        }
    }
    /// 已有完整回复的 Step 给出结构化回复与各槽位由阶段决定的结果；无回复节点返回 None。
    pub fn step_content(&self) -> Option<StepContent> {
        match self {
            Self::Step {
                reply: Some(assistant),
                slots,
                ..
            } => Some(StepContent {
                assistant: assistant.clone(),
                results: slots.iter().map(super::close::resolve_slot).collect(),
            }),
            _ => None,
        }
    }
    /// 模型读路径、写事务与全库 DFS 共用同一份步骤投影。
    pub(super) fn path_record(
        &self,
        session: SessionId,
        id: NodeId,
    ) -> Result<Option<PathRecord<'_>>> {
        let record = match self {
            Self::Root => return Ok(None),
            Self::Input {
                accepted_at,
                timezone,
                input,
                ..
            } => super::read::input_record(id, *accepted_at, timezone.as_ref(), input),
            Self::ContextOp { op, .. } => PathRecord::Op { id, op },
            Self::Step {
                attempts, slots, ..
            } => {
                if let Some(mut content) = self.step_content() {
                    for (result, slot) in content.results.iter_mut().zip(slots) {
                        result.subcalls.clone_from(&slot.subcalls);
                    }
                    return Ok(Some(PathRecord::step_or_stopped(
                        id,
                        Some(content),
                        std::iter::empty(),
                    )));
                }
                let mut stopped = Vec::with_capacity(attempts.len());
                for attempt in attempts {
                    let (partial_text, cause) = match &attempt.progress {
                        AttemptProgress::Sent => (None, StopCause::ProcessExit),
                        AttemptProgress::Ended {
                            end:
                                AttemptEnd::Stopped {
                                    cause,
                                    partial_text,
                                },
                            ..
                        } => (partial_text.as_deref(), cause.clone()),
                        AttemptProgress::Ended {
                            end: AttemptEnd::Completed { .. },
                            ..
                        } => {
                            return Err(super::corrupt(
                                "nodes",
                                &format!("{session}/{}", id.0),
                                "无完整回复的步骤不能包含已完成尝试",
                            ));
                        }
                    };
                    stopped.push(lattice_context::StoppedAttempt {
                        partial_text,
                        cause,
                    });
                }
                PathRecord::step_or_stopped(id, None, stopped)
            }
        };
        Ok(Some(record))
    }
    /// Step 节点中所有安排过重试的尝试提示。
    pub fn retry_notices(&self) -> Result<Vec<RetryNotice>> {
        match self {
            Self::Step { attempts, .. } => super::close::retry_notices(attempts),
            _ => Ok(Vec::new()),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRecord {
    pub session_id: SessionId,
    pub project_path: ProjectPath,
    pub current: NodeId,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}
pub use lattice_conversation::StopCause;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicTurnOutcome {
    Completed,
    Failed,
    Cancelled,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSummary {
    pub outcome: PublicTurnOutcome,
    pub notice: Option<Notice>,
    pub progress: StepProgress,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryNotice {
    pub attempt: u32,
    pub delay_ms: u64,
    pub notice: Notice,
}
pub use lattice_conversation::UsageSummary;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "progress", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepProgress {
    Reserved,
    Requesting,
    Executing,
    Closed { end: StepEnd },
}
impl StepProgress {
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord {
    pub origin: AttemptOrigin,
    pub usage: Option<TokenUsage>,
    pub usage_kind: lattice_conversation::UsageCompleteness,
    pub cost: Option<lattice_conversation::CostEstimate>,
    pub progress: AttemptProgress,
    pub retry_delay_ms: Option<u64>,
}
pub use lattice_conversation::{Protocol as AttemptProtocol, ReplayOrigin as AttemptOrigin};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "progress", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttemptProgress {
    Sent,
    Ended {
        end: AttemptEnd,
        diagnostic: AttemptDiagnostic,
    },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "end", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttemptEnd {
    Completed {
        #[serde(deserialize_with = "Option::deserialize")]
        finish_reason: Option<lattice_conversation::FinishReason>,
    },
    Stopped {
        cause: StopCause,
        #[serde(deserialize_with = "deserialize_partial_text")]
        partial_text: Option<String>,
    },
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptDiagnostic {
    pub provider_error: Option<String>,
    pub invalid_batch: Option<ToolCallValidation>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "end", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepEnd {
    Continue,
    Finish,
    Stop { cause: StopCause },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationSlot {
    pub binding: InvocationBinding,
    pub progress: SlotProgress,
    /// 明细从同一读事务的 subcalls 表装入，不随 Step 编码。
    #[serde(skip)]
    pub subcalls: Vec<lattice_conversation::SubcallRecord>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "progress", rename_all = "snake_case", deny_unknown_fields)]
pub enum SlotProgress {
    Registered,
    Started,
    Terminal { result: StoredToolResult },
}
/// 真实终态结果只能经 `prepare_terminal` 构造，调用方不能伪造摘要。
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationTerminal {
    pub(super) result: StoredToolResult,
}
impl InvocationTerminal {
    pub fn result(&self) -> &StoredToolResult {
        &self.result
    }
}
pub use lattice_conversation::{
    IndeterminateCause, ResultPayload, StepContent, StoredToolResult, SuccessContent, ToolError,
};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationIndexEntry {
    pub address: ToolCallAddress,
}

/// 纯投喂一条上下文输入（不开启 Turn）。
#[derive(Clone)]
pub struct FeedInput {
    pub session_id: SessionId,
    pub project_path: ProjectPath,
    pub channel: Channel,
    pub input: super::TurnInput,
    pub accepted_at: Timestamp,
    pub timezone: InputTimeZone,
    pub expected_position: Option<NodeId>,
}

/// 显式追加一条批量上下文操作（不开启 Turn）。
#[derive(Clone)]
pub struct ApplyContextOp {
    pub session_id: SessionId,
    pub project_path: ProjectPath,
    pub op: ContextOp,
    pub blobs: std::collections::BTreeMap<[u8; 32], Vec<u8>>,
    pub accepted_at: Timestamp,
    pub expected_position: Option<NodeId>,
}

impl ApplyContextOp {
    /// 构造不携带新增图片的上下文操作请求。
    pub fn new(
        session_id: SessionId,
        project_path: ProjectPath,
        op: ContextOp,
        accepted_at: Timestamp,
    ) -> Self {
        Self {
            session_id,
            project_path,
            op,
            blobs: std::collections::BTreeMap::new(),
            accepted_at,
            expected_position: None,
        }
    }

    /// 附加本次操作中 `ReplaceInput` 引用的新增图片字节。
    pub fn with_blobs(mut self, blobs: std::collections::BTreeMap<[u8; 32], Vec<u8>>) -> Self {
        self.blobs = blobs;
        self
    }

    /// 指定写入前期望的会话当前位置基线。
    pub fn with_expected_position(mut self, expected_position: Option<NodeId>) -> Self {
        self.expected_position = expected_position;
        self
    }
}

/// 独立触发一轮模型推理（不追加 `Node::Input`，要求当前路径有效模型上下文以有效输入结尾）。
#[derive(Clone)]
pub struct TriggerTurn {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub project_path: ProjectPath,
    pub trigger_channel: Channel,
    pub config: FrozenTurnConfig,
    pub accepted_at: Timestamp,
    pub settings_version: super::SettingsVersion,
    pub expected_position: Option<NodeId>,
}

/// 原子投喂 `1..=N` 条上下文输入并触发一轮模型推理。
#[derive(Clone)]
pub struct AcceptTurn {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub project_path: ProjectPath,
    pub trigger_channel: Channel,
    pub inputs: Vec<(Channel, super::TurnInput)>,
    pub config: FrozenTurnConfig,
    pub accepted_at: Timestamp,
    pub timezone: InputTimeZone,
    pub settings_version: super::SettingsVersion,
    pub expected_position: Option<NodeId>,
}
#[derive(Debug, Clone, PartialEq)]
pub enum AcceptedTurn {
    Accepted(TurnDetail),
    Existing(TurnDetail),
}
#[derive(Clone)]
pub struct AttemptStopped {
    pub key: ModelAttemptKey,
    pub origin: AttemptOrigin,
    pub usage: Option<TokenUsage>,
    pub usage_kind: lattice_conversation::UsageCompleteness,
    pub cost: Option<lattice_conversation::CostEstimate>,
    pub cause: StopCause,
    pub partial_text: Option<String>,
    pub diagnostic: AttemptDiagnostic,
    pub retry_delay_ms: Option<u64>,
}
#[derive(Clone)]
pub struct CompleteReply {
    pub finish_reason: lattice_conversation::FinishReason,
    pub key: ModelAttemptKey,
    pub origin: AttemptOrigin,
    pub usage: Option<TokenUsage>,
    pub usage_kind: lattice_conversation::UsageCompleteness,
    pub cost: Option<lattice_conversation::CostEstimate>,
    pub message: NativeMessage<UnboundToolCall>,
}
#[derive(Clone)]
pub struct RegisteredCalls {
    pub node: NodeId,
    pub key: StepKey,
    pub reply: NativeMessage<BoundToolCall>,
    pub bindings: Vec<InvocationBinding>,
}
/// 仅 `start_invocation` 提交成功后取得；不能复制、反序列化或自行构造。
///
/// ```compile_fail
/// fn duplicate(started: lattice_session::store::StartedInvocation) {
///     let _copy = started.clone();
/// }
/// ```
///
/// ```compile_fail
/// let _: lattice_session::store::StartedInvocation = serde_json::from_str("{}").unwrap();
/// ```
///
/// ```compile_fail
/// fn forge(binding: lattice_session::store::InvocationBinding) {
///     let _ = lattice_session::store::StartedInvocation { binding };
/// }
/// ```
#[derive(Debug)]
pub struct StartedInvocation {
    pub(super) binding: InvocationBinding,
}
impl StartedInvocation {
    pub fn binding(&self) -> &InvocationBinding {
        &self.binding
    }
}
#[derive(Debug)]
pub struct TerminalInput {
    pub invocation_id: InvocationId,
    pub terminal: InvocationTerminal,
}
/// 协调层在两次分发之间停止执行的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchStop {
    Cancelled,
    Deadline,
    ProcessExit,
}
impl From<DispatchStop> for StopCause {
    fn from(stop: DispatchStop) -> Self {
        match stop {
            DispatchStop::Cancelled => Self::Cancelled,
            DispatchStop::Deadline => Self::Deadline,
            DispatchStop::ProcessExit => Self::ProcessExit,
        }
    }
}
#[derive(Debug)]
pub enum CloseStep {
    Finish(Box<CompleteReply>),
    Continue { key: StepKey },
    StopExecuting { key: StepKey, stop: DispatchStop },
    StopBetweenRequests { turn_id: TurnId, cause: StopCause },
}
#[derive(Debug, Clone, PartialEq)]
pub struct ClosedStep {
    pub step: StepDetail,
    pub next_node: Option<NodeRef>,
    pub summary: TurnSummary,
}
#[derive(Debug)]
pub enum AttemptStopResult {
    RetryReady { next_attempt: u32 },
    Closed(Box<ClosedStep>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionListRow {
    pub session_id: SessionId,
    pub project_path: ProjectPath,
    pub current: NodeId,
    pub node_count: u64,
    pub unclosed_turn: Option<TurnId>,
    pub updated_at: Timestamp,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHeader {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub turn_id: Option<TurnId>,
    pub kind: NodeKind,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeKind {
    Root,
    Input,
    ContextOp,
    Step { ordinal: u32 },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogRow {
    pub node: NodeHeader,
    pub current: bool,
    pub turn_start: Option<TurnLogSummary>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnLogSummary {
    pub turn_id: TurnId,
    pub summary: TurnSummary,
    pub agent_name: AgentName,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionLog {
    pub session: SessionRecord,
    pub current_agent: Option<AgentName>,
    pub unclosed_turn: Option<TurnId>,
    pub nodes: Vec<LogRow>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionUsage {
    pub session_id: SessionId,
    pub position: NodeId,
    pub turns: Vec<TurnUsageRow>,
    pub path_total: UsageSummary,
    pub session_total: UsageSummary,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnUsageRow {
    pub turn_id: TurnId,
    pub start_node: NodeId,
    pub provider: ProviderId,
    pub model: ModelId,
    pub usage: UsageSummary,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnDetail {
    pub turn_id: TurnId,
    pub session_id: SessionId,
    pub start_node: NodeId,
    /// 同一次 `submit` 写事务内随本轮一并写入的输入节点（独立 `trigger` 为空），不代表本轮独占的模型上下文。
    pub input_nodes: Vec<NodeId>,
    pub agent_name: AgentName,
    pub accepted_at: Timestamp,
    pub ended_at: Timestamp,
    pub summary: TurnSummary,
    pub usage: Box<UsageSummary>,
    pub steps: Vec<StepDetail>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDetail {
    pub node: NodeId,
    pub key: StepKey,
    pub progress: StepProgress,
    pub end: StepEnd,
    pub attempts: Vec<AttemptDetail>,
    pub slots: Vec<SlotDetail>,
    pub updated_at: Timestamp,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptDetail {
    pub attempt: u32,
    pub origin: AttemptOrigin,
    pub usage: Option<TokenUsage>,
    pub usage_kind: lattice_conversation::UsageCompleteness,
    pub cost: Option<lattice_conversation::CostEstimate>,
    pub progress: AttemptProgressDetail,
    pub end: AttemptEndDetail,
    pub retry_delay_ms: Option<u64>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "progress", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttemptProgressDetail {
    Sent,
    Ended {
        end: AttemptEnd,
        diagnostic: Option<String>,
    },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "end", rename_all = "snake_case", deny_unknown_fields)]
pub enum AttemptEndDetail {
    Completed {
        step: ModelMessageAddress,
        #[serde(deserialize_with = "Option::deserialize")]
        finish_reason: Option<lattice_conversation::FinishReason>,
    },
    Stopped {
        cause: StopCause,
        diagnostic: Option<String>,
        #[serde(deserialize_with = "deserialize_partial_text")]
        partial_text: Option<String>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotDetail {
    pub invocation_id: InvocationId,
    pub binding: BindingIdentity,
    pub progress: SlotState,
    pub subcalls: Vec<lattice_conversation::SubcallRecord>,
    pub outcome: ToolResultOutcome,
    pub reason: Option<SlotReason>,
    pub material: MaterialSummary,
}
// 保持对话条目变体直接承载扁平视图数据，与 IPC/存储合同字段形状一致，不暴露物理存储类型。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConversationEntry {
    Input {
        node: NodeId,
        accepted_at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<InputTimeZone>,
        input: ContextInput,
    },
    ContextOp {
        node: NodeId,
        accepted_at: Timestamp,
        op: ContextOp,
    },
    Step {
        node: NodeId,
        step: StepDetail,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_name: Option<AgentName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<StepContent>,
        retries: Vec<RetryNotice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<TurnSummary>,
    },
}
impl ConversationEntry {
    pub fn node(&self) -> NodeId {
        match self {
            Self::Input { node, .. } | Self::ContextOp { node, .. } | Self::Step { node, .. } => {
                *node
            }
        }
    }

    pub fn turn_id(&self) -> Option<TurnId> {
        match self {
            Self::Step { step, .. } => Some(step.key.turn_id),
            Self::Input { .. } | Self::ContextOp { .. } => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct SessionView {
    pub session: SessionRecord,
    pub current_agent: Option<AgentName>,
    pub settings: super::SessionSettings,
    pub entries: Vec<ConversationEntry>,
    pub has_more: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T, C> {
    pub items: Vec<T>,
    pub next: Option<C>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum SlotState {
    Registered,
    Started,
    Terminal {
        outcome: ToolResultOutcome,
        reason: Option<SlotReason>,
        material: MaterialSummary,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SlotReason {
    Failed { code: String },
    Indeterminate(IndeterminateCause),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MaterialSummary {
    Available {
        #[serde(with = "hex_digest")]
        digest: [u8; 32],
        byte_length: u64,
    },
    OutputTooLarge {
        #[serde(with = "hex_digest")]
        digest: [u8; 32],
        byte_length: u64,
    },
    NoContent,
}

redacted_debug!(
    AttemptEnd,
    AttemptStopped,
    Node,
    ConversationEntry,
    Notice,
    SlotProgress,
    AttemptDiagnostic,
    InvocationTerminal,
    FeedInput,
    ApplyContextOp,
    TriggerTurn,
    AcceptTurn,
    CompleteReply,
    RegisteredCalls,
    AttemptProgressDetail,
    AttemptEndDetail
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitFailureKind {
    TransactionPoisoned,
    OutcomeUnknown,
}
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session store not initialized: {path}")]
    NotInitialized { path: PathBuf },
    #[error("legacy stores must be archived or removed by the operator: {paths:?}")]
    LegacyStores { paths: Vec<PathBuf> },
    #[error("unsupported version at {path} in {table}/{key}: {found}, supported {supported}")]
    UnsupportedVersion {
        path: PathBuf,
        table: String,
        key: String,
        found: u32,
        supported: u32,
    },
    #[error("session store corruption in {table}/{key}: {detail}")]
    Corruption {
        table: String,
        key: String,
        detail: String,
    },
    #[error("invalid input {field}: {detail}")]
    InvalidInput { field: &'static str, detail: String },
    #[error("上下文操作无效：{0}")]
    Context(#[from] lattice_context::ContextError),
    #[error("{kind} not found: {id}")]
    NotFound { kind: &'static str, id: String },
    #[error("request identity conflict: {turn_id}")]
    Conflict { turn_id: TurnId },
    #[error("session busy: {session_id}")]
    Busy { session_id: SessionId },
    #[error("invalid session execution lock capability")]
    InvalidLockCapability,
    #[error("invalid transition for {turn_id}: {detail}")]
    InvalidTransition { turn_id: TurnId, detail: String },
    #[error("invocation ids already occupied: {ids:?}")]
    InvocationCollision { ids: Vec<InvocationId> },
    #[error("session already exists: {session_id}")]
    SessionCollision { session_id: SessionId },
    #[error("session project binding mismatch: {session_id}")]
    BindingMismatch { session_id: SessionId },
    #[error("session settings changed: {session_id}")]
    SettingsChanged { session_id: SessionId },
    #[error("会话当前位置已变更：{session_id}（期望 @{}，实际 @{}）", .expected.0, .actual.0)]
    PositionChanged {
        session_id: SessionId,
        expected: NodeId,
        actual: NodeId,
    },
    #[error("sequence exhausted: {kind}")]
    SequenceExhausted { kind: &'static str },
    #[error("writes disabled; close and reopen the database")]
    WriteDisabled,
    #[error("commit failed ({kind:?}); close and reopen the database: {source}")]
    CommitFailed {
        kind: CommitFailureKind,
        #[source]
        source: redb::CommitError,
    },
    #[error("created target durability unknown: {path}: {source}")]
    CreationDurabilityUnknown {
        path: PathBuf,
        #[source]
        source: lattice_store::StoreError,
    },
    #[error("database: {0}")]
    Database(#[from] redb::DatabaseError),
    #[error("transaction: {0}")]
    Transaction(#[from] redb::TransactionError),
    #[error("storage: {0}")]
    Storage(#[from] redb::StorageError),
    #[error("durability configuration: {0}")]
    Durability(#[from] redb::SetDurabilityError),
    #[error("{operation} at {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("storage kernel: {0}")]
    Kernel(#[from] lattice_store::StoreError),
}

fn deserialize_partial_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    let partial_text = Option::<String>::deserialize(deserializer)?;
    if partial_text.as_ref().is_some_and(|text| {
        text.is_empty() || text.len() > lattice_conversation::MAX_ASSISTANT_CONTENT_BYTES
    }) {
        return Err(serde::de::Error::custom(
            "停止尝试的部分正文必须非空且不超过字节上限",
        ));
    }
    Ok(partial_text)
}
