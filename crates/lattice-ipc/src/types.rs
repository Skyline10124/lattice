// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 本地 IPC 共享请求、响应、视图与错误类型。

use std::path::PathBuf;

use lattice_context::{Channel, ContextInspection, ContextOp};
use lattice_conversation::{Effort, ImageRef, ModelId, ModelRef, ProviderId, SessionId, TurnId};
use lattice_session::{
    AgentName, CallerTimeZone,
    store::{
        ConversationEntry, NodeId, Page, SessionLog, SessionRecord, SessionUsage, SettingsVersion,
        TurnDetail, TurnSummary, UsageSummary,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    auth::{AuthKey, AuthStatus, RevocationStatus},
    models::{ModelCandidateQuery, ModelCandidates},
};

pub const WATCH_TURNS: u32 = 10;
pub const HISTORY_TURNS: u32 = 10;
pub const MAX_HISTORY_TURNS: u32 = 100;

/// 客户端对立即可纠正的请求冲突给出明确提示，不与 Busy 或存储错误混同。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestConflict {
    TurnIdUsed,
    SessionExists,
    BindingMismatch,
    SettingsChanged,
    PositionChanged,
}

impl std::fmt::Display for RequestConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TurnIdUsed => "TurnId is already in use",
            Self::SessionExists => "session already exists",
            Self::BindingMismatch => "session is bound to another workspace",
            Self::SettingsChanged => "session settings changed",
            Self::PositionChanged => "session position changed",
        })
    }
}

pub use RequestConflict as ConflictReason;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnRef {
    pub session_id: SessionId,
    pub turn_id: TurnId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TextSegment {
    Text { text: String },
    Reasoning { text: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuthRemoval {
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation: Option<RevocationStatus>,
}

/// Response 的结构体变体不受严格解析约束，载荷单独成结构体才能拒绝未知字段。
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthLoggedOut {
    pub revocation: RevocationStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TurnView {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub start_node: NodeId,
    /// 仅表示同一次 `submit` 写事务内一并写入的输入节点（独立 `trigger` 为空），不代表该轮独占的模型上下文。
    pub input_nodes: Vec<NodeId>,
    pub agent_name: String,
    pub accepted_at: chrono::DateTime<chrono::Utc>,
    pub ended_at: chrono::DateTime<chrono::Utc>,
    pub summary: TurnSummary,
    pub usage: Box<UsageSummary>,
}

impl From<&TurnDetail> for TurnView {
    fn from(turn: &TurnDetail) -> Self {
        Self {
            session_id: turn.session_id,
            turn_id: turn.turn_id,
            start_node: turn.start_node,
            input_nodes: turn.input_nodes.clone(),
            agent_name: turn.agent_name.as_str().to_owned(),
            accepted_at: turn.accepted_at,
            ended_at: turn.ended_at,
            summary: turn.summary.clone(),
            usage: turn.usage.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnLookup {
    Accepted { turn: TurnDetail },
    InFlight,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionHead {
    pub session_id: SessionId,
    pub position: NodeId,
    pub agent: String,
    pub model: Option<ModelId>,
    pub provider: Option<ProviderId>,
    pub effort: Option<Effort>,
    pub node_names: Vec<String>,
    pub settings_version: SettingsVersion,
    pub turn_id: Option<TurnId>,
    pub owner: bool,
    pub diagnostic: Option<LocalError>,
    pub path_replaced: bool,
    /// 仅窗口头（初始快照、重连重载、路径替换）显式给出窗口之前是否仍有更早历史；增量头与单次查询为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_older: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextUpdate {
    pub node: NodeId,
    pub attempt: u32,
    pub offset: usize,
    pub segments: Vec<TextSegment>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewUpdate {
    Head(SessionHead),
    Entry {
        #[serde(flatten)]
        entry: Box<ConversationEntry>,
    },
    Text(TextUpdate),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LocalHistory {
    pub entries: Vec<ConversationEntry>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionListRow {
    #[serde(flatten)]
    pub session: lattice_session::store::SessionListRow,
    pub owner: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelStatus {
    Pending,
    Taken,
    NotTaken,
    Unknown,
    Moot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "error", rename_all = "snake_case")]
pub enum ConnectionStatus {
    Eof,
    Idle,
    Error(LocalError),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum SubmissionResult {
    Accepted {
        turn: TurnView,
    },
    Rejected {
        error: LocalError,
    },
    NotAccepted,
    Unknown {
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<LocalError>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmissionReceipt {
    pub turn_id: TurnId,
    #[serde(flatten)]
    pub result: SubmissionResult,
    pub recovered: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum SubmissionUpdate {
    Sending {
        turn_id: TurnId,
        session_id: SessionId,
    },
    Receipt(SubmissionReceipt),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ConfigureResult {
    Configured {
        head: SessionHead,
        adjustment: Option<EffortAdjustment>,
    },
    Rejected {
        error: LocalError,
    },
    Unknown {
        error: Option<LocalError>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LocalUpdate {
    Submit {
        #[serde(flatten)]
        update: SubmissionUpdate,
    },
    Configure {
        session_id: SessionId,
        #[serde(flatten)]
        result: ConfigureResult,
    },
    Cancel {
        turn_id: TurnId,
        status: CancelStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        owned: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<LocalError>,
    },
    Head(SessionHead),
    Entry {
        #[serde(flatten)]
        entry: Box<ConversationEntry>,
    },
    Text(TextUpdate),
    Connection {
        #[serde(flatten)]
        status: ConnectionStatus,
    },
    Error {
        #[serde(flatten)]
        error: LocalError,
    },
}

impl From<ViewUpdate> for LocalUpdate {
    fn from(value: ViewUpdate) -> Self {
        match value {
            ViewUpdate::Head(head) => Self::Head(head),
            ViewUpdate::Entry { entry } => Self::Entry { entry },
            ViewUpdate::Text(text) => Self::Text(text),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct LocalError {
    pub kind: LocalErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConflictReason>,
    pub recovery: Option<RecoveryNeed>,
    pub store: Option<Box<StoreDiagnostic>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryNeed {
    pub turn: Option<TurnRef>,
    pub cause: RecoveryCause,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryCause {
    CommitFailed,
    WriteDisabled,
    WorkerFailed,
    ReopenFailed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoreDiagnostic {
    NotInitialized {
        path: PathBuf,
    },
    LegacyStores {
        paths: Vec<PathBuf>,
    },
    UnsupportedVersion {
        path: PathBuf,
        table: String,
        key: String,
        found: u32,
        supported: u32,
    },
    Corruption {
        table: String,
        key: String,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LocalErrorKind {
    BadRequest,
    NotFound,
    Conflict,
    Busy,
    Stopping,
    StoreUnavailable,
    Internal,
    NotRunning,
    Transport,
    Protocol,
    Permission,
    AlreadyRunning,
    /// 已有后台的 IPC 魔数版本与本端不同（更旧或更新）。客户端不替换它，也不兼容其他版本的协议。
    IncompatibleBackend,
}

pub type Result<T> = std::result::Result<T, LocalError>;

impl LocalError {
    pub fn new(kind: LocalErrorKind, message: &str) -> Self {
        Self {
            kind,
            message: message.into(),
            conflict: None,
            recovery: None,
            store: None,
        }
    }

    pub fn recovery(cause: RecoveryCause) -> Self {
        Self {
            recovery: Some(RecoveryNeed { turn: None, cause }),
            ..Self::new(
                LocalErrorKind::StoreUnavailable,
                "session store recovery required",
            )
        }
    }
}

impl From<std::io::Error> for LocalError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                Self::new(LocalErrorKind::NotRunning, "本地连接目标不存在或拒绝连接")
            }
            std::io::ErrorKind::PermissionDenied => Self::new(
                LocalErrorKind::Permission,
                "本地连接权限不足；回执状态可能未知",
            ),
            _ => Self::new(LocalErrorKind::Transport, "本地连接失败；回执状态可能未知"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreUpgradePlan {
    pub from_version: u32,
    pub to_version: u32,
    #[serde(with = "path_bytes")]
    pub backup_path: PathBuf,
    #[serde(with = "path_bytes::vec")]
    pub old_backups: Vec<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreHardCutInfo {
    pub from_version: u32,
    pub to_version: u32,
    pub cut_version: u32,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreNoMigrationReason {
    /// 低于保留起点（如会话库 `11`、IM 台账 `1`），不补转换。
    BelowRetentionFloor { min_version: u32 },
    /// 高于当前二进制支持的格式版本（如回退旧二进制）。
    NewerThanSupported,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreNoMigrationPathInfo {
    pub found_version: u32,
    pub supported_version: u32,
    pub reason: StoreNoMigrationReason,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreFormatStatus {
    NotInitialized,
    Current {
        version: u32,
    },
    UpgradeAvailable {
        plan: StoreUpgradePlan,
    },
    /// 有登记的转换，但目录中已有与升级前副本同名的文件（任何类型）；须先移走该文件才能升级。
    BackupExists {
        plan: StoreUpgradePlan,
    },
    HardCut {
        info: StoreHardCutInfo,
    },
    NoMigrationPath {
        info: StoreNoMigrationPathInfo,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreBackupCleanupWarning {
    #[serde(with = "path_bytes")]
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StoreUpgradeReport {
    pub from_version: u32,
    pub to_version: u32,
    #[serde(with = "path_bytes")]
    pub backup_path: PathBuf,
    #[serde(with = "path_bytes::vec")]
    pub removed_old_backups: Vec<PathBuf>,
    pub cleanup_warnings: Vec<StoreBackupCleanupWarning>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreUpgradeFailureStage {
    Backup,
    PrepareTransaction,
    Transform,
    Validate,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreUpgradeResult {
    /// 已是当前格式，未写或删除副本（重试安全）。
    AlreadyCurrent { version: u32 },
    /// 正常提交成功，已清理更早副本（清理失败仅作非致命告警）。
    Upgraded { report: StoreUpgradeReport },
    /// 转换链上存在硬切，未写副本，库保持原样。
    HardCut { info: StoreHardCutInfo },
    /// 没有可用转换链（低于保留起点或高于当前支持版本），未写副本。
    NoMigrationPath { info: StoreNoMigrationPathInfo },
    /// 提交前失败：事务确定未提交，库与既有副本保持原样。
    BeforeCommitFailed {
        from_version: u32,
        to_version: u32,
        failed_version: u32,
        stage: StoreUpgradeFailureStage,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "path_bytes::option"
        )]
        backup_path: Option<PathBuf>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<Box<StoreDiagnostic>>,
    },
    /// 提交返回错误，经重新打开与整库严格校验后，确认已升级到当前格式；保留全部副本不删除。
    CommitVerifiedUpgraded {
        from_version: u32,
        to_version: u32,
        #[serde(with = "path_bytes")]
        backup_path: PathBuf,
    },
    /// 提交返回错误，经重新打开核对元信息版本后，确认事务未生效、库仍保持升级前版本；保留全部副本不删除。
    CommitVerifiedNotUpgraded {
        from_version: u32,
        to_version: u32,
        #[serde(with = "path_bytes")]
        backup_path: PathBuf,
    },
    /// 提交返回错误，且重开核对无法确认实际状态；保留全部副本不删除。
    CommitOutcomeUnknown {
        from_version: u32,
        to_version: u32,
        #[serde(with = "path_bytes")]
        backup_path: PathBuf,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<Box<StoreDiagnostic>>,
    },
}

mod path_bytes {
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        path.as_os_str().as_bytes().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    pub(super) mod option {
        use super::*;

        pub(crate) fn serialize<S: Serializer>(
            path: &Option<PathBuf>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            path.as_ref()
                .map(|path| path.as_os_str().as_bytes())
                .serialize(serializer)
        }

        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<PathBuf>, D::Error> {
            Ok(Option::<Vec<u8>>::deserialize(deserializer)?
                .map(|bytes| PathBuf::from(OsString::from_vec(bytes))))
        }
    }

    pub(super) mod vec {
        use super::*;

        pub(crate) fn serialize<S: Serializer>(
            paths: &[PathBuf],
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            paths
                .iter()
                .map(|path| path.as_os_str().as_bytes())
                .collect::<Vec<_>>()
                .serialize(serializer)
        }

        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Vec<PathBuf>, D::Error> {
            Ok(Vec::<Vec<u8>>::deserialize(deserializer)?
                .into_iter()
                .map(|bytes| PathBuf::from(OsString::from_vec(bytes)))
                .collect())
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ConfigureSession {
    New(SessionId),
    Existing(SessionId),
}

impl ConfigureSession {
    pub fn id(self) -> SessionId {
        match self {
            Self::New(id) | Self::Existing(id) => id,
        }
    }

    #[cfg(test)]
    fn is_new(self) -> bool {
        matches!(self, Self::New(_))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConfigureRequest {
    pub session: ConfigureSession,
    #[serde(with = "path_bytes")]
    pub workspace: PathBuf,
    pub agent: Option<AgentName>,
    pub model: Option<ModelRef>,
    pub effort: Option<Effort>,
    pub node_names: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EffortAdjustment {
    pub from: Option<Effort>,
    pub to: Option<Effort>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ConfigureReply {
    pub head: SessionHead,
    pub adjustment: Option<EffortAdjustment>,
}

mod image_field {
    use base64::{Engine, display::Base64Display, engine::general_purpose::STANDARD};
    use lattice_conversation::ImageRef;
    use serde::{Deserializer, Serializer};

    pub trait Encode {
        fn encode_image<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    }

    impl Encode for Vec<u8> {
        fn encode_image<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&Base64Display::new(self, &STANDARD))
        }
    }

    impl Encode for ImageRef {
        fn encode_image<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str("")
        }
    }

    pub trait Decode: Sized {
        fn decode_image<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
    }

    struct Base64Visitor;

    impl serde::de::Visitor<'_> for Base64Visitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("标准 base64 编码的图片字符串")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            STANDARD
                .decode(value)
                .map_err(|_| E::custom("图片字段不是合法的标准 base64 字符串"))
        }
    }

    impl Decode for Vec<u8> {
        fn decode_image<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_str(Base64Visitor)
        }
    }

    pub(super) fn serialize<I: Encode, S: Serializer>(
        image: &I,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        image.encode_image(serializer)
    }

    pub(super) fn deserialize<'de, I: Decode, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<I, D::Error> {
        I::decode_image(deserializer)
    }
}

/// 私有请求片段不实现正文 Debug；图片在线上按标准 base64 编码。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    deny_unknown_fields,
    bound(
        serialize = "I: image_field::Encode",
        deserialize = "I: image_field::Decode",
    )
)]
pub enum UserInputPart<I = Vec<u8>> {
    Text {
        text: String,
    },
    Image {
        #[serde(with = "image_field")]
        image: I,
    },
}

/// 单条带来源通道的用户输入；不实现正文 Debug，避免明文或原始图片字节泄露到日志。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "UserInputPart<I>: Serialize",
        deserialize = "UserInputPart<I>: Deserialize<'de>",
    )
)]
pub struct TurnInputItem<I = Vec<u8>> {
    pub channel: Channel,
    pub parts: Vec<UserInputPart<I>>,
}

/// 私有请求不实现正文 Debug；两种身份均在发送之前确定。
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "TurnInputItem<I>: Serialize",
        deserialize = "TurnInputItem<I>: Deserialize<'de>",
    )
)]
pub struct TurnRequest<I = Vec<u8>> {
    pub turn_id: TurnId,
    pub session: SessionId,
    #[serde(with = "path_bytes")]
    pub workspace: PathBuf,
    pub trigger_channel: Channel,
    pub inputs: Vec<TurnInputItem<I>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<CallerTimeZone>,
    pub expected_settings: Option<SettingsVersion>,
    pub expected_position: Option<NodeId>,
}

impl<I> TurnRequest<I> {
    /// 构造单输入条目的轮次提交请求，触发通道与输入通道保持一致。
    pub fn single(
        turn_id: TurnId,
        session: SessionId,
        workspace: PathBuf,
        channel: Channel,
        parts: Vec<UserInputPart<I>>,
        expected_settings: Option<SettingsVersion>,
        expected_position: Option<NodeId>,
    ) -> Self {
        Self {
            turn_id,
            session,
            workspace,
            trigger_channel: channel.clone(),
            inputs: vec![TurnInputItem { channel, parts }],
            timezone: None,
            expected_settings,
            expected_position,
        }
    }

    /// 为提交请求附带可选的调用方时区上下文。
    pub fn with_timezone(mut self, timezone: Option<CallerTimeZone>) -> Self {
        self.timezone = timezone;
        self
    }
}

/// 读取图片字节之前的待发请求，图片段只持 `ImageRef`，只用于 `ipc::encoded_submit_len` 计长。
pub type PlannedTurnRequest = TurnRequest<ImageRef>;

/// 仅向会话追加用户输入而不触发轮次的私有请求；不实现正文 Debug。
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "UserInputPart<I>: Serialize",
        deserialize = "UserInputPart<I>: Deserialize<'de>",
    )
)]
pub struct FeedRequest<I = Vec<u8>> {
    pub session: SessionId,
    #[serde(with = "path_bytes")]
    pub workspace: PathBuf,
    pub channel: Channel,
    pub parts: Vec<UserInputPart<I>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<CallerTimeZone>,
    pub expected_position: Option<NodeId>,
}

/// 读取图片字节之前的待发 `feed` 请求，只用于 `ipc::encoded_feed_len` 计长。
pub type PlannedFeedRequest = FeedRequest<ImageRef>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FeedReply {
    pub session_id: SessionId,
    pub node: NodeId,
}

/// 随 `ContextOpRequest` 附带的原始图片载荷；线上按标准 base64 编码，不实现 Debug。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "I: image_field::Encode",
        deserialize = "I: image_field::Decode",
    )
)]
pub struct ContextImage<I = Vec<u8>> {
    #[serde(with = "image_field")]
    pub image: I,
}

/// 向会话追加上下文编辑操作的私有请求；可能携带替代正文或图片字节，不实现 Debug。
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "ContextImage<I>: Serialize",
        deserialize = "ContextImage<I>: Deserialize<'de>",
    )
)]
pub struct ContextOpRequest<I = Vec<u8>> {
    pub session: SessionId,
    #[serde(with = "path_bytes")]
    pub workspace: PathBuf,
    pub op: ContextOp,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ContextImage<I>>,
    pub expected_position: Option<NodeId>,
}

/// 读取图片字节之前的待发 `context_op` 请求，只用于 `ipc::encoded_context_op_len` 计长。
pub type PlannedContextOpRequest = ContextOpRequest<ImageRef>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContextOpReply {
    pub session_id: SessionId,
    pub node: NodeId,
}

/// 在不新增用户输入的前提下触发新轮次的请求；两种身份均在发送之前确定。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TriggerRequest {
    pub turn_id: TurnId,
    pub session: SessionId,
    #[serde(with = "path_bytes")]
    pub workspace: PathBuf,
    pub trigger_channel: Channel,
    pub expected_settings: Option<SettingsVersion>,
    pub expected_position: Option<NodeId>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InspectReply {
    pub session_id: SessionId,
    pub position: NodeId,
    pub inspection: ContextInspection,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "acceptance", rename_all = "snake_case")]
pub enum Acceptance {
    Accepted {
        turn: TurnView,
    },
    ConfirmationUnknown {
        turn_id: TurnId,
        session_id: SessionId,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImMountResult {
    Mounted,
    UsingPreviousConfiguration { reason: String },
    Unmounted { reason: String },
    Disabled,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImAuthSetReply {
    pub mount: ImMountResult,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImAuthRemoveReply {
    pub removed: bool,
    pub mount: ImMountResult,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImLedgerUpgradeReply {
    pub result: StoreUpgradeResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<ImMountResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImCredentialStatus {
    Present,
    Missing,
    Invalid { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImPlatformAuthStatus {
    pub platform: String,
    pub credential: ImCredentialStatus,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImAuthStatus {
    pub platforms: Vec<ImPlatformAuthStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ComponentState {
    Mounted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        configuration_error: Option<String>,
    },
    Unmounted {
        reason: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ComponentStatus {
    pub name: String,
    pub state: ComponentState,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonStatus {
    pub epoch: String,
    pub build_id: String,
    pub protocol_version: u8,
    pub store_format_version: u32,
    pub stopping: bool,
    pub owners: usize,
    pub unconfirmed_operations: usize,
    pub components: Vec<ComponentStatus>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    StoreFormat {},
    UpgradeStore {},
    ImLedgerFormat {},
    UpgradeImLedger {},
    Status,
    Stop,
    AuthSet {
        provider: String,
        key: AuthKey,
    },
    AuthRemove {
        provider: String,
    },
    AuthLogin {
        provider: String,
    },
    AuthLogout {
        provider: String,
    },
    // 空结构让 serde 拒绝额外字段，避免静默忽略误发给查询的 key。
    AuthStatus {},
    ImAuthSet {
        platform: String,
        token: AuthKey,
    },
    ImAuthRemove {
        platform: String,
    },
    ImAuthStatus {},
    ImReload {},
    Models {
        query: ModelCandidateQuery,
    },
    ModelsRefresh {},
    ResolveSession {
        prefix: String,
    },
    List {
        after: Option<SessionId>,
        limit: u32,
    },
    Log {
        session_id: SessionId,
    },
    Usage {
        session_id: String,
    },
    Turn {
        turn_id: TurnId,
    },
    Head {
        session_id: SessionId,
    },
    History {
        session_id: SessionId,
        before: NodeId,
        turns: u32,
    },
    Rewind {
        session_id: SessionId,
        target: NodeId,
        #[serde(with = "path_bytes")]
        workspace: PathBuf,
    },
    Configure {
        request: ConfigureRequest,
    },
    Submit {
        request: TurnRequest,
    },
    Feed {
        request: FeedRequest,
    },
    ContextOp {
        request: ContextOpRequest,
    },
    Trigger {
        request: TriggerRequest,
    },
    Inspect {
        session_id: SessionId,
        position: Option<NodeId>,
    },
    Cancel {
        turn_id: TurnId,
    },
    Watch {
        session_id: SessionId,
    },
}

/// 与 `Request::Submit` 同构的计长包装；与 `Request` 的一致性由计长精确性测试守卫。
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum PlannedSubmit<'a> {
    Submit { request: &'a PlannedTurnRequest },
}

/// 与 `Request::Feed` 同构的计长包装；与 `Request` 的一致性由计长精确性测试守卫。
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum PlannedFeed<'a> {
    Feed { request: &'a PlannedFeedRequest },
}

/// 与 `Request::ContextOp` 同构的计长包装；与 `Request` 的一致性由计长精确性测试守卫。
#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum PlannedContextOp<'a> {
    ContextOp {
        request: &'a PlannedContextOpRequest,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "response", content = "value", rename_all = "snake_case")]
pub enum Response {
    StoreFormat(StoreFormatStatus),
    UpgradeStore(StoreUpgradeResult),
    ImLedgerFormat(StoreFormatStatus),
    UpgradeImLedger(ImLedgerUpgradeReply),
    Status(DaemonStatus),
    AuthUpdated,
    AuthRemoved(AuthRemoval),
    AuthLoggedOut(AuthLoggedOut),
    AuthStatus(AuthStatus),
    ImAuthSet(ImAuthSetReply),
    ImAuthRemove(ImAuthRemoveReply),
    ImAuthStatus(ImAuthStatus),
    ImReload(ImMountResult),
    Models(ModelCandidates),
    ModelsRefreshed,
    Session(SessionRecord),
    Sessions(Page<SessionListRow, SessionId>),
    Log(SessionLog),
    Usage(Box<SessionUsage>),
    Turn(TurnLookup),
    Head(SessionHead),
    History(LocalHistory),
    Rewind(SessionRecord),
    Configure(ConfigureReply),
    Acceptance(Acceptance),
    Feed(FeedReply),
    ContextOp(ContextOpReply),
    Inspect(InspectReply),
    View(ViewUpdate),
    Cancelled { owned: bool },
    Error(LocalError),
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    use super::*;

    #[test]
    fn store_upgrade_paths_and_unknown_fields() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Paths {
            #[serde(with = "path_bytes::option")]
            optional: Option<PathBuf>,
            #[serde(with = "path_bytes::vec")]
            paths: Vec<PathBuf>,
        }
        let path = PathBuf::from(OsStr::from_bytes(b"/tmp/store-\xff\xfe"));
        for value in [
            Paths {
                optional: None,
                paths: vec![],
            },
            Paths {
                optional: Some(path.clone()),
                paths: vec![path],
            },
        ] {
            let wire = serde_json::to_value(&value).unwrap();
            assert_eq!(serde_json::from_value::<Paths>(wire).unwrap(), value);
        }
        for operation in [
            "store_format",
            "upgrade_store",
            "im_ledger_format",
            "upgrade_im_ledger",
        ] {
            assert!(
                serde_json::from_value::<Request>(serde_json::json!({"operation": operation}))
                    .is_ok(),
                "升级操作应能解码"
            );
            assert!(
                serde_json::from_value::<Request>(
                    serde_json::json!({"operation": operation, "extra": 1})
                )
                .is_err(),
                "升级操作应拒绝未知字段"
            );
        }
        assert!(
            serde_json::from_value::<StoreFormatStatus>(
                serde_json::json!({"status": "current", "version": 11, "extra": 1})
            )
            .is_err(),
            "格式状态应拒绝未知字段"
        );
    }

    #[test]
    fn request_shapes_preserve_configure_and_submit_identities() {
        let sid = SessionId::parse("3f8b2c1a7d4e4f5a8b9c0d1e2f3a4b5c").unwrap();
        let tid = TurnId::parse("3f8b2c1a-7d4e-4f5a-8b9c-0d1e2f3a4b5c").unwrap();
        let raw_workspace = b"/tmp/proj-\xff\xfe/work";
        let non_utf8_ws = PathBuf::from(OsStr::from_bytes(raw_workspace));
        let version: SettingsVersion =
            serde_json::from_value(serde_json::json!("ab".repeat(32))).unwrap();
        for (session, agent, model, effort) in [
            (
                ConfigureSession::New(sid),
                Some(AgentName::parse("local-test").unwrap()),
                None,
                None,
            ),
            (
                ConfigureSession::Existing(sid),
                None,
                Some(ModelRef::parse("local/org/model").unwrap()),
                Some(Effort::High),
            ),
        ] {
            let configure_req = ConfigureRequest {
                session,
                workspace: non_utf8_ws.clone(),
                agent,
                model,
                effort,
                node_names: None,
            };
            let wire = serde_json::to_value(&configure_req).unwrap();
            assert_eq!(
                wire["workspace"],
                serde_json::to_value(raw_workspace.as_slice()).unwrap(),
                "configure 请求的 workspace 线上表示应为原始字节数组"
            );
            assert_eq!(
                wire["session"][if session.is_new() { "new" } else { "existing" }],
                sid.to_string()
            );
            let wrapped = serde_json::json!({"operation":"configure","request":wire});
            assert!(
                matches!(serde_json::from_value::<Request>(wrapped.clone()).unwrap(), Request::Configure { request: decoded } if decoded == configure_req)
            );
            assert_eq!(
                serde_json::to_value(Request::Configure {
                    request: configure_req
                })
                .unwrap(),
                wrapped
            );
            let mut extra = wrapped;
            extra["request"]["extra_field"] = serde_json::json!(true);
            assert!(
                serde_json::from_value::<Request>(extra).is_err(),
                "ConfigureRequest 必须拒绝未知字段"
            );
        }
        let cli_channel = Channel::parse("cli").unwrap();
        let tui_channel = Channel::parse("tui").unwrap();
        for (expected_settings, expected_position) in
            [(None, None), (Some(version), Some(NodeId(4)))]
        {
            let png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            let request = TurnRequest {
                turn_id: tid,
                session: sid,
                workspace: non_utf8_ws.clone(),
                trigger_channel: cli_channel.clone(),
                inputs: vec![
                    TurnInputItem {
                        channel: cli_channel.clone(),
                        parts: vec![
                            UserInputPart::Text {
                                text: "前文".into(),
                            },
                            UserInputPart::Image { image: png_bytes },
                            UserInputPart::Text {
                                text: "后文".into(),
                            },
                        ],
                    },
                    TurnInputItem {
                        channel: tui_channel.clone(),
                        parts: vec![UserInputPart::Text {
                            text: "补充输入".into(),
                        }],
                    },
                ],
                timezone: expected_position.map(|_| {
                    CallerTimeZone::user(
                        lattice_session::IanaTimeZone::parse("Asia/Shanghai").unwrap(),
                    )
                }),
                expected_settings,
                expected_position,
            };
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(
                wire["workspace"],
                serde_json::to_value(raw_workspace.as_slice()).unwrap(),
                "submit 请求的 workspace 线上表示应为原始字节数组"
            );
            assert_eq!(wire["session"], sid.to_string());
            assert_eq!(wire["trigger_channel"], "cli");
            assert_eq!(
                wire["inputs"][0]["parts"][1],
                serde_json::json!({"kind": "image", "image": "iVBORw0KGgo="}),
                "图片片段线上字段应为标准 base64 字符串"
            );
            let submit = serde_json::json!({"operation":"submit","request":wire});
            assert!(
                matches!(serde_json::from_value::<Request>(submit.clone()).unwrap(), Request::Submit { request: decoded } if decoded == request),
                "submit 请求往返解码后应保持一致"
            );
            assert_eq!(
                serde_json::to_value(Request::Submit { request }).unwrap(),
                submit
            );
            let mut bad_base64 = submit.clone();
            bad_base64["request"]["inputs"][0]["parts"][1]["image"] =
                serde_json::json!("not-valid-base64!");
            assert!(
                serde_json::from_value::<Request>(bad_base64).is_err(),
                "非法 base64 图片字段必须被拒绝"
            );
            let mut extra_part = submit.clone();
            extra_part["request"]["inputs"][0]["parts"][0]["extra"] = serde_json::json!(1);
            assert!(
                serde_json::from_value::<Request>(extra_part).is_err(),
                "UserInputPart 必须拒绝未知字段"
            );
            let mut extra_item = submit.clone();
            extra_item["request"]["inputs"][0]["extra"] = serde_json::json!(1);
            assert!(
                serde_json::from_value::<Request>(extra_item).is_err(),
                "TurnInputItem 必须拒绝未知字段"
            );
            let mut extra = submit;
            extra["configuration"] = serde_json::json!({"profile_toml":"untrusted"});
            assert!(serde_json::from_value::<Request>(extra).is_err());
        }
        let feed_req = FeedRequest {
            session: sid,
            workspace: non_utf8_ws.clone(),
            channel: cli_channel.clone(),
            parts: vec![
                UserInputPart::Text {
                    text: "背景说明".into(),
                },
                UserInputPart::Image {
                    image: b"\x89PNG\r\n\x1a\n".to_vec(),
                },
            ],
            timezone: Some(CallerTimeZone::client(
                lattice_session::IanaTimeZone::parse("America/New_York").unwrap(),
            )),
            expected_position: Some(NodeId(2)),
        };
        let feed_wire = serde_json::to_value(Request::Feed {
            request: feed_req.clone(),
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_value::<Request>(feed_wire.clone()).unwrap(), Request::Feed { request } if request == feed_req),
            "feed 请求往返解码后应保持一致"
        );
        let mut feed_extra = feed_wire;
        feed_extra["request"]["extra"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<Request>(feed_extra).is_err(),
            "FeedRequest 必须拒绝未知字段"
        );

        let context_op_req = ContextOpRequest {
            session: sid,
            workspace: non_utf8_ws.clone(),
            op: ContextOp::new(
                tui_channel.clone(),
                vec![lattice_context::ContextEdit::omit_node(NodeId(1))],
            )
            .unwrap(),
            images: vec![ContextImage {
                image: b"\x89PNG\r\n\x1a\n".to_vec(),
            }],
            expected_position: Some(NodeId(3)),
        };
        let context_op_wire = serde_json::to_value(Request::ContextOp {
            request: context_op_req.clone(),
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_value::<Request>(context_op_wire.clone()).unwrap(), Request::ContextOp { request } if request == context_op_req),
            "context_op 请求往返解码后应保持一致"
        );
        let mut op_extra = context_op_wire;
        op_extra["request"]["images"][0]["extra"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<Request>(op_extra).is_err(),
            "ContextImage 必须拒绝未知字段"
        );

        let trigger_req = TriggerRequest {
            turn_id: tid,
            session: sid,
            workspace: non_utf8_ws.clone(),
            trigger_channel: cli_channel,
            expected_settings: Some(version),
            expected_position: Some(NodeId(4)),
        };
        let trigger_wire = serde_json::to_value(Request::Trigger {
            request: trigger_req.clone(),
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_value::<Request>(trigger_wire.clone()).unwrap(), Request::Trigger { request } if request == trigger_req),
            "trigger 请求往返解码后应保持一致"
        );
        let mut trigger_extra = trigger_wire;
        trigger_extra["request"]["extra"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<Request>(trigger_extra).is_err(),
            "TriggerRequest 必须拒绝未知字段"
        );

        let inspect_wire = serde_json::to_value(Request::Inspect {
            session_id: sid,
            position: Some(NodeId(2)),
        })
        .unwrap();
        assert!(
            matches!(
                serde_json::from_value::<Request>(inspect_wire.clone()).unwrap(),
                Request::Inspect {
                    session_id,
                    position: Some(NodeId(2)),
                } if session_id == sid
            ),
            "inspect 请求往返解码后应保持一致"
        );
        let mut inspect_extra = inspect_wire;
        inspect_extra["extra"] = serde_json::json!(1);
        assert!(
            serde_json::from_value::<Request>(inspect_extra).is_err(),
            "Inspect 请求必须拒绝未知字段"
        );
        let rewind_wire = serde_json::to_value(Request::Rewind {
            session_id: sid,
            target: NodeId(0),
            workspace: non_utf8_ws.clone(),
        })
        .unwrap();
        assert_eq!(
            rewind_wire["workspace"],
            serde_json::to_value(raw_workspace.as_slice()).unwrap(),
            "rewind 请求的 workspace 线上表示应为原始字节数组"
        );
        assert!(matches!(
            serde_json::from_value::<Request>(rewind_wire).unwrap(),
            Request::Rewind { session_id, target: NodeId(0), workspace }
                if session_id == sid && workspace == non_utf8_ws
        ));
        for (query, expected_wire) in [
            (
                ModelCandidateQuery::List {
                    provider: Some(ProviderId::parse("local").unwrap()),
                    ready_only: true,
                },
                serde_json::json!({"operation":"models","query":{"list":{"provider":"local","ready_only":true}}}),
            ),
            (
                ModelCandidateQuery::Target(ModelRef::parse("local/org/model").unwrap()),
                serde_json::json!({"operation":"models","query":{"target":"local/org/model"}}),
            ),
        ] {
            assert_eq!(
                serde_json::to_value(Request::Models {
                    query: query.clone()
                })
                .unwrap(),
                expected_wire
            );
            assert!(
                matches!(serde_json::from_value::<Request>(expected_wire).unwrap(), Request::Models { query: decoded } if decoded == query)
            );
        }
        assert!(
            serde_json::from_value::<Request>(
                serde_json::json!({"operation":"models","provider":"local"})
            )
            .is_err()
        );
        assert!(
            matches!(serde_json::from_value::<Request>(serde_json::json!({"operation":"turn","turn_id":tid})).unwrap(), Request::Turn { turn_id } if turn_id == tid)
        );
        assert!(
            matches!(serde_json::from_value::<Request>(serde_json::json!({"operation":"cancel","turn_id":tid})).unwrap(), Request::Cancel { turn_id } if turn_id == tid)
        );
        assert!(
            serde_json::from_value::<Request>(
                serde_json::json!({"operation":"cancel","turn_id":tid,"session_id":sid})
            )
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(Request::Head { session_id: sid }).unwrap(),
            serde_json::json!({"operation":"head", "session_id":sid})
        );
        assert!(
            matches!(serde_json::from_value::<Request>(serde_json::json!({"operation":"head", "session_id":sid})).unwrap(), Request::Head { session_id } if session_id == sid)
        );
        assert!(
            serde_json::from_value::<Request>(
                serde_json::json!({"operation":"head", "session_id":sid, "turn_id":tid})
            )
            .is_err()
        );
        let head = SessionHead {
            model: Some(ModelId::parse("test").unwrap()),
            provider: Some(ProviderId::parse("openai-compatible").unwrap()),
            effort: None,
            node_names: vec![],
            settings_version: version,
            session_id: sid,
            position: NodeId(0),
            agent: "local-test".into(),
            turn_id: None,
            owner: false,
            diagnostic: None,
            path_replaced: false,
            has_older: None,
        };
        assert_eq!(
            serde_json::to_value(Response::Head(head.clone())).unwrap(),
            serde_json::json!({"response":"head", "value":{
                "session_id":sid, "position":0, "agent":"local-test", "turn_id":null,
                "model":"test", "provider":"openai-compatible", "effort":null,
                "node_names":[], "settings_version":version,
                "owner":false, "diagnostic":null, "path_replaced":false,
            }})
        );
        assert_eq!(
            serde_json::to_value(Response::Configure(ConfigureReply {
                head,
                adjustment: Some(EffortAdjustment {
                    from: Some(Effort::High),
                    to: None,
                }),
            }))
            .unwrap()["value"]["adjustment"],
            serde_json::json!({"from":"high","to":null}),
        );
        let error = LocalError::new(LocalErrorKind::Busy, "busy");
        assert!(
            serde_json::to_value(error)
                .unwrap()
                .get("conflict")
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(TurnLookup::InFlight).unwrap(),
            serde_json::json!({"status":"in_flight"})
        );
    }

    #[test]
    fn request_conflict_display_messages() {
        for (reason, text) in [
            (RequestConflict::TurnIdUsed, "TurnId is already in use"),
            (RequestConflict::SessionExists, "session already exists"),
            (
                RequestConflict::BindingMismatch,
                "session is bound to another workspace",
            ),
            (RequestConflict::SettingsChanged, "session settings changed"),
            (RequestConflict::PositionChanged, "session position changed"),
        ] {
            assert_eq!(reason.to_string(), text);
        }
    }

    #[test]
    fn im_and_component_wire_types_reject_unknown_fields() {
        for bad_request in [
            serde_json::json!({"operation":"im_auth_set","platform":"telegram","token":"1:abc","extra":1}),
            serde_json::json!({"operation":"im_auth_remove","platform":"telegram","extra":1}),
            serde_json::json!({"operation":"im_auth_status","extra":1}),
            serde_json::json!({"operation":"im_reload","extra":1}),
        ] {
            assert!(
                serde_json::from_value::<Request>(bad_request.clone()).is_err(),
                "IM 请求必须拒绝未知字段：{bad_request}"
            );
        }
        assert!(
            serde_json::from_value::<ImMountResult>(
                serde_json::json!({"status":"unmounted","reason":"x","extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImMountResult>(
                serde_json::json!({"status":"using_previous_configuration","reason":"x","extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImAuthSetReply>(
                serde_json::json!({"mount":{"status":"mounted"},"extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImAuthRemoveReply>(
                serde_json::json!({"removed":true,"mount":{"status":"disabled"},"extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImLedgerUpgradeReply>(
                serde_json::json!({"result":{"outcome":"already_current","version":2},"mount":{"status":"mounted"},"extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImCredentialStatus>(
                serde_json::json!({"status":"invalid","reason":"x","extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImPlatformAuthStatus>(
                serde_json::json!({"platform":"telegram","credential":{"status":"missing"},"extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ImAuthStatus>(serde_json::json!({"platforms":[],"extra":1}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ComponentState>(
                serde_json::json!({"status":"mounted","extra":1})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ComponentStatus>(
                serde_json::json!({"name":"im","state":{"status":"mounted"},"extra":1})
            )
            .is_err()
        );
    }
}
