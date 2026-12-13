// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! IM 运行态台账（`<state-root>/lattice/im/ledger`）：维护对话会话绑定、入站事件相位流转、滑动窗口清理与版本升级迁移。

mod migrations;
mod upgrade;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    sync::Arc,
};

use chrono::{DateTime, Utc};
use lattice_ipc::{IanaTimeZone, SessionId, TurnId};
use lattice_store::{PrivateDirectory, PrivateFileError, PrivateFileOperation, StateLayout};
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, SeqAccess, Visitor},
};
use tokio::sync::Mutex;

use crate::identity::{ChatKey, InboundId};

pub use upgrade::{query_ledger_format, upgrade_ledger};

pub(super) const IM_STATE_SUBDIR: &str = "im";
pub(super) const LEDGER_FILE_NAME: &str = "ledger";
pub(super) const LEDGER_VERSION: u32 = 3;
pub(super) const MAX_LEDGER_BYTES: usize = 16 * 1024 * 1024;

fn format_unsupported_version(found: u32, supported: u32) -> &'static str {
    if found < supported {
        "im/ledger：台账格式过旧，请执行 `lattice im reload --upgrade-ledger` 或 `lattice daemon restart`"
    } else {
        "im/ledger：台账来自较新版本的 LATTICE，请安装最新版本的 LATTICE"
    }
}

/// 台账读写与校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LedgerError {
    /// 台账目录或文件权限、属主、类型或大小违规。
    #[error("im/ledger：{0}")]
    InvalidFile(&'static str),
    /// 台账格式版本与当前二进制支持的版本不符（打开时不自动迁移，严禁覆盖原文件）。
    #[error("{}", format_unsupported_version(*found, *supported))]
    UnsupportedVersion { found: u32, supported: u32 },
    /// 台账内容损坏或相位组合非法（严禁覆盖为空台账）。
    #[error("im/ledger：台账内容损坏（{0}）")]
    Corrupt(&'static str),
    /// 系统 I/O 或阻塞任务执行失败。
    #[error("im/ledger：{0}")]
    Io(String),
    /// 所属网关实例已退出或被宿主强制中止，阻止滞后的阻塞写入覆盖新实例台账。
    #[error("im/ledger：所属网关实例已退出，已取消滞后的台账发布")]
    PublicationClosed,
}

impl From<PrivateFileError> for LedgerError {
    fn from(err: PrivateFileError) -> Self {
        map_private_error(err)
    }
}

/// 单代网关实例的台账发布门闩：在原子重命名临界区内与实例生命周期同步，
/// 防止强制中止实例后滞留于阻塞线程池中的写入任务覆盖新实例数据。
#[derive(Clone, Debug)]
pub(crate) struct LedgerPublicationLatch {
    open: Arc<std::sync::Mutex<bool>>,
}

impl Default for LedgerPublicationLatch {
    fn default() -> Self {
        Self::new()
    }
}

impl LedgerPublicationLatch {
    pub(crate) fn new() -> Self {
        Self {
            open: Arc::new(std::sync::Mutex::new(true)),
        }
    }

    pub(crate) fn close(&self) {
        let mut guard = self.open.lock().expect("台账发布门闩锁不应中毒");
        *guard = false;
    }
}

/// 绑定单次 `PreparedImGateway::run` 生命周期的 RAII 门闩守卫：无论正常返回、异常展开还是强制取消，丢弃时立即封闭发布。
pub(crate) struct LedgerPublicationGuard {
    latch: LedgerPublicationLatch,
}

impl LedgerPublicationGuard {
    pub(crate) fn new(latch: LedgerPublicationLatch) -> Self {
        Self { latch }
    }
}

impl Drop for LedgerPublicationGuard {
    fn drop(&mut self) {
        self.latch.close();
    }
}

fn replace_ledger_guarded(
    im_dir: &PrivateDirectory,
    bytes: &[u8],
    latch: &LedgerPublicationLatch,
) -> Result<(), LedgerError> {
    im_dir.replace_guarded(
        OsStr::new(LEDGER_FILE_NAME),
        bytes,
        || {
            let guard = latch.open.lock().expect("台账发布门闩锁不应中毒");
            if !*guard {
                return Err(LedgerError::PublicationClosed);
            }
            Ok(guard)
        },
        |_guard| {},
    )
}

/// 单条入站事件在台账中的持久相位记录。
///
/// 台账只记录身份键、相位与投递完成时间，不保存消息正文、图片字节、回复正文、平台凭据、轮询游标或草稿编号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InboundRecord {
    /// 已登记并确认平台，尚未得出后台准入结果。
    Registered {
        chat: ChatKey,
        session: SessionId,
        turn: TurnId,
    },
    /// 后台已持久接受该轮次，等待终态并发送最终回复。
    Accepted {
        chat: ChatKey,
        session: SessionId,
        turn: TurnId,
    },
    /// 多图相册中并入首条轮次的其余分片条目（重投时静默确认，不单独驱动提交或恢复）。
    Merged {
        chat: ChatKey,
        session: SessionId,
        turn: TurnId,
        delivered_at: DateTime<Utc>,
    },
    /// 普通消息已发出最终回复（或遭平台 400/403 拒收）。
    DeliveredTurn {
        chat: ChatKey,
        session: SessionId,
        turn: TurnId,
        delivered_at: DateTime<Utc>,
    },
    /// 不创建轮次的落账命令（`/new`、`/timezone` 设置与清除）已在同一次写入中更新状态并完成登记。
    DeliveredReset {
        chat: ChatKey,
        delivered_at: DateTime<Utc>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LedgerData {
    pub(super) bindings: BTreeMap<ChatKey, SessionId>,
    pub(super) timezones: BTreeMap<ChatKey, IanaTimeZone>,
    pub(super) inbound: BTreeMap<InboundId, InboundRecord>,
}

#[derive(Serialize)]
struct LedgerWireWrite<'a> {
    version: u32,
    bindings: &'a BTreeMap<ChatKey, SessionId>,
    timezones: &'a BTreeMap<ChatKey, IanaTimeZone>,
    inbound: BTreeMap<&'a InboundId, RawInboundEntryWrite<'a>>,
}

#[derive(Serialize)]
struct RawInboundEntryWrite<'a> {
    phase: &'static str,
    chat: &'a ChatKey,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<TurnId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivered_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LedgerWireRead {
    pub(super) version: u32,
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    pub(super) bindings: BTreeMap<ChatKey, SessionId>,
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    pub(super) timezones: BTreeMap<ChatKey, IanaTimeZone>,
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    pub(super) inbound: BTreeMap<InboundId, RawInboundEntryRead>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LedgerWireReadV2 {
    pub(super) version: u32,
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    pub(super) bindings: BTreeMap<ChatKey, SessionId>,
    #[serde(deserialize_with = "deserialize_unique_btreemap")]
    pub(super) inbound: BTreeMap<InboundId, RawInboundEntryRead>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawInboundEntryRead {
    pub(super) phase: String,
    pub(super) chat: ChatKey,
    #[serde(default)]
    pub(super) session: Option<SessionId>,
    #[serde(default)]
    pub(super) turn: Option<TurnId>,
    #[serde(default)]
    pub(super) delivered_at: Option<DateTime<Utc>>,
}

fn deserialize_unique_btreemap<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Ord + Deserialize<'de>,
    V: Deserialize<'de>,
{
    struct UniqueMapVisitor<K, V>(std::marker::PhantomData<fn() -> (K, V)>);

    impl<'de, K, V> Visitor<'de> for UniqueMapVisitor<K, V>
    where
        K: Ord + Deserialize<'de>,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("不含重复键的映射表")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<K, V>()? {
                if values.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("台账映射表包含重复键"));
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueMapVisitor(std::marker::PhantomData))
}

struct StrictJsonValue(serde_json::Value);

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictValueVisitor;

        impl<'de> Visitor<'de> for StrictValueVisitor {
            type Value = serde_json::Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("不含重复键的合法 JSON 值")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(serde_json::Value::Number)
                    .ok_or_else(|| serde::de::Error::custom("不支持非有限浮点数"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(value))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(item) = seq.next_element::<StrictJsonValue>()? {
                    values.push(item.0);
                }
                Ok(serde_json::Value::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = serde_json::Map::new();
                while let Some((key, value)) = map.next_entry::<String, StrictJsonValue>()? {
                    if values.insert(key, value.0).is_some() {
                        return Err(serde::de::Error::custom("台账映射表包含重复键"));
                    }
                }
                Ok(serde_json::Value::Object(values))
            }
        }

        deserializer.deserialize_any(StrictValueVisitor).map(Self)
    }
}

/// 以无重复键、无尾随字节的严格模式解析原始 JSON，用于在反序列化当前版本字段前可靠提取 `version`。
pub(super) fn parse_strict_json_value(bytes: &[u8]) -> Result<serde_json::Value, LedgerError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let value = StrictJsonValue::deserialize(&mut de).map_err(|err| {
        if err.to_string().contains("台账映射表包含重复键") {
            LedgerError::Corrupt("台账映射表包含重复键")
        } else {
            LedgerError::Corrupt("JSON 语法、字段或键约束校验失败")
        }
    })?;
    de.end()
        .map_err(|_| LedgerError::Corrupt("JSON 末尾包含多余尾随字节"))?;
    Ok(value.0)
}

/// 从严格解析的顶层 JSON 对象中提取 `u32` 格式版本号。
pub(super) fn extract_version(value: &serde_json::Value) -> Result<u32, LedgerError> {
    let Some(object) = value.as_object() else {
        return Err(LedgerError::Corrupt("JSON 语法、字段或键约束校验失败"));
    };
    let Some(raw_version) = object.get("version").and_then(serde_json::Value::as_u64) else {
        return Err(LedgerError::Corrupt("JSON 语法、字段或键约束校验失败"));
    };
    u32::try_from(raw_version).map_err(|_| LedgerError::Corrupt("JSON 语法、字段或键约束校验失败"))
}

impl RawInboundEntryRead {
    pub(super) fn into_record(self) -> Result<InboundRecord, LedgerError> {
        match self.phase.as_str() {
            "registered" => match (self.session, self.turn, self.delivered_at) {
                (Some(session), Some(turn), None) => Ok(InboundRecord::Registered {
                    chat: self.chat,
                    session,
                    turn,
                }),
                _ => Err(LedgerError::Corrupt(
                    "registered 条目必须同时包含 session 与 turn，且不得包含 delivered_at",
                )),
            },
            "accepted" => match (self.session, self.turn, self.delivered_at) {
                (Some(session), Some(turn), None) => Ok(InboundRecord::Accepted {
                    chat: self.chat,
                    session,
                    turn,
                }),
                _ => Err(LedgerError::Corrupt(
                    "accepted 条目必须同时包含 session 与 turn，且不得包含 delivered_at",
                )),
            },
            "merged" => match (self.session, self.turn, self.delivered_at) {
                (Some(session), Some(turn), Some(delivered_at)) => Ok(InboundRecord::Merged {
                    chat: self.chat,
                    session,
                    turn,
                    delivered_at,
                }),
                _ => Err(LedgerError::Corrupt(
                    "merged 条目必须同时包含 session、turn 与 delivered_at",
                )),
            },
            "delivered" => {
                let Some(delivered_at) = self.delivered_at else {
                    return Err(LedgerError::Corrupt("delivered 条目缺少 delivered_at"));
                };
                match (self.session, self.turn) {
                    (Some(session), Some(turn)) => Ok(InboundRecord::DeliveredTurn {
                        chat: self.chat,
                        session,
                        turn,
                        delivered_at,
                    }),
                    (None, None) => Ok(InboundRecord::DeliveredReset {
                        chat: self.chat,
                        delivered_at,
                    }),
                    _ => Err(LedgerError::Corrupt(
                        "delivered 条目的 session 与 turn 必须同时存在或同时省略",
                    )),
                }
            }
            _ => Err(LedgerError::Corrupt("未知入站相位标签")),
        }
    }
}

pub(super) fn parse_ledger_bytes(bytes: &[u8]) -> Result<LedgerData, LedgerError> {
    let value = parse_strict_json_value(bytes)?;
    let version = extract_version(&value)?;
    if version != LEDGER_VERSION {
        return Err(LedgerError::UnsupportedVersion {
            found: version,
            supported: LEDGER_VERSION,
        });
    }
    let wire: LedgerWireRead = serde_json::from_value(value)
        .map_err(|_| LedgerError::Corrupt("JSON 语法、字段或键约束校验失败"))?;
    debug_assert_eq!(wire.version, LEDGER_VERSION);
    let mut inbound = BTreeMap::new();
    for (id, raw) in wire.inbound {
        inbound.insert(id, raw.into_record()?);
    }
    Ok(LedgerData {
        bindings: wire.bindings,
        timezones: wire.timezones,
        inbound,
    })
}

fn serialize_ledger_data(data: &LedgerData) -> Result<Vec<u8>, LedgerError> {
    let mut inbound = BTreeMap::new();
    for (id, record) in &data.inbound {
        let raw = match record {
            InboundRecord::Registered {
                chat,
                session,
                turn,
            } => RawInboundEntryWrite {
                phase: "registered",
                chat,
                session: Some(*session),
                turn: Some(*turn),
                delivered_at: None,
            },
            InboundRecord::Accepted {
                chat,
                session,
                turn,
            } => RawInboundEntryWrite {
                phase: "accepted",
                chat,
                session: Some(*session),
                turn: Some(*turn),
                delivered_at: None,
            },
            InboundRecord::Merged {
                chat,
                session,
                turn,
                delivered_at,
            } => RawInboundEntryWrite {
                phase: "merged",
                chat,
                session: Some(*session),
                turn: Some(*turn),
                delivered_at: Some(*delivered_at),
            },
            InboundRecord::DeliveredTurn {
                chat,
                session,
                turn,
                delivered_at,
            } => RawInboundEntryWrite {
                phase: "delivered",
                chat,
                session: Some(*session),
                turn: Some(*turn),
                delivered_at: Some(*delivered_at),
            },
            InboundRecord::DeliveredReset { chat, delivered_at } => RawInboundEntryWrite {
                phase: "delivered",
                chat,
                session: None,
                turn: None,
                delivered_at: Some(*delivered_at),
            },
        };
        inbound.insert(id, raw);
    }
    let wire = LedgerWireWrite {
        version: LEDGER_VERSION,
        bindings: &data.bindings,
        timezones: &data.timezones,
        inbound,
    };
    let mut bytes = serde_json::to_vec_pretty(&wire)
        .map_err(|_| LedgerError::Io("序列化台账 JSON 失败".into()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn serialize_checked_ledger_data(
    data: &LedgerData,
    max_bytes: usize,
) -> Result<Vec<u8>, LedgerError> {
    let bytes = serialize_ledger_data(data)?;
    if bytes.len() > max_bytes {
        return Err(LedgerError::InvalidFile("台账文件超过 16 MiB 大小上限"));
    }
    Ok(bytes)
}

fn prune_expired_delivered(
    data: &mut LedgerData,
    now: DateTime<Utc>,
    redelivery_window: chrono::Duration,
) -> bool {
    let mut active_turns = BTreeSet::new();
    for record in data.inbound.values() {
        if let InboundRecord::Registered { turn, .. } | InboundRecord::Accepted { turn, .. } =
            record
        {
            active_turns.insert(*turn);
        }
    }

    let before_len = data.inbound.len();
    data.inbound.retain(|_, record| match record {
        InboundRecord::DeliveredTurn { delivered_at, .. }
        | InboundRecord::DeliveredReset { delivered_at, .. } => {
            now.signed_duration_since(*delivered_at) <= redelivery_window
        }
        InboundRecord::Merged {
            turn, delivered_at, ..
        } => {
            now.signed_duration_since(*delivered_at) <= redelivery_window
                || active_turns.contains(turn)
        }
        InboundRecord::Registered { .. } | InboundRecord::Accepted { .. } => true,
    });
    data.inbound.len() != before_len
}

pub(super) fn map_private_error(error: PrivateFileError) -> LedgerError {
    match error {
        PrivateFileError::InvalidName => {
            LedgerError::InvalidFile("状态目录或台账文件名包含非法路径分量")
        }
        PrivateFileError::WrongOwner => {
            LedgerError::InvalidFile("台账及所属状态目录必须归当前用户所有")
        }
        PrivateFileError::NotADirectory | PrivateFileError::DirectorySymlink => {
            LedgerError::InvalidFile("状态目录及 im 子目录必须是真实目录且不得为符号链接")
        }
        PrivateFileError::BroadDirectoryPermissions => {
            LedgerError::InvalidFile("状态目录或 im 子目录权限过宽（须为 0700）")
        }
        PrivateFileError::DirectoryDisappeared => {
            LedgerError::Io("状态目录在台账操作期间消失".into())
        }
        PrivateFileError::FileSymlink | PrivateFileError::NotARegularFile => {
            LedgerError::InvalidFile("台账文件必须是普通文件且不得为符号链接")
        }
        PrivateFileError::BroadFilePermissions => {
            LedgerError::InvalidFile("台账文件权限过宽（须为 0600）")
        }
        PrivateFileError::FileTooLarge { .. } => {
            LedgerError::InvalidFile("台账文件超过 16 MiB 大小上限")
        }
        PrivateFileError::DirectorySyncAfterReplace { source } => LedgerError::Io(format!(
            "替换台账文件后同步目录失败（{}）",
            io_kind_label(source.kind())
        )),
        PrivateFileError::Io { operation, source } => {
            let op_label = match operation {
                PrivateFileOperation::CreateDirectory => "创建状态目录",
                PrivateFileOperation::OpenDirectory | PrivateFileOperation::OpenFile => {
                    "打开台账目录或文件"
                }
                PrivateFileOperation::InspectDirectory | PrivateFileOperation::InspectFile => {
                    "检查台账目录或文件元数据"
                }
                PrivateFileOperation::ReadFile => "读取台账文件",
                PrivateFileOperation::CreateTemporaryFile => "创建临时台账文件",
                PrivateFileOperation::InspectTemporaryFile => "检查临时台账文件元数据",
                PrivateFileOperation::WriteTemporaryFile => "写入临时台账文件",
                PrivateFileOperation::SyncTemporaryFile => "刷盘临时台账文件",
                PrivateFileOperation::ReplaceFile => "原子替换台账文件",
            };
            LedgerError::Io(format!(
                "{op_label}失败（{}）",
                io_kind_label(source.kind())
            ))
        }
    }
}

pub(super) fn io_kind_label(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "路径不存在",
        std::io::ErrorKind::PermissionDenied => "权限不足",
        std::io::ErrorKind::NotADirectory => "目标不是目录",
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => "输入无效",
        _ => "系统 I/O 错误",
    }
}

pub(super) fn open_im_state_dir(layout: &StateLayout) -> Result<PrivateDirectory, LedgerError> {
    let lattice_dir =
        PrivateDirectory::open_or_create(layout.lattice_root()).map_err(map_private_error)?;
    lattice_dir
        .child(OsStr::new(IM_STATE_SUBDIR), true)
        .map_err(map_private_error)?
        .ok_or(LedgerError::InvalidFile("创建 im 状态目录未返回句柄"))
}

struct LedgerMeta {
    layout: StateLayout,
    redelivery_window: chrono::Duration,
    max_bytes: usize,
    latch: LedgerPublicationLatch,
}

#[cfg(test)]
type ReplaceGateTriple = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
);

#[cfg(test)]
struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);

#[cfg(test)]
impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
static TEST_REPLACE_GATES: std::sync::Mutex<BTreeMap<std::path::PathBuf, ReplaceGateTriple>> =
    std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
type TransientWriteFault = (InboundId, tokio::sync::oneshot::Sender<()>);

#[cfg(test)]
static TEST_TRANSIENT_WRITE_ERRORS: std::sync::Mutex<
    BTreeMap<std::path::PathBuf, TransientWriteFault>,
> = std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
struct DeliveredWriteFault {
    remaining_failures: Option<usize>,
    hit_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

#[cfg(test)]
static TEST_DELIVERED_WRITE_FAULTS: std::sync::Mutex<
    BTreeMap<(std::path::PathBuf, InboundId), DeliveredWriteFault>,
> = std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
pub(crate) struct DeliveredWriteFaultGuard {
    key: (std::path::PathBuf, InboundId),
}

#[cfg(test)]
impl Drop for DeliveredWriteFaultGuard {
    fn drop(&mut self) {
        TEST_DELIVERED_WRITE_FAULTS
            .lock()
            .expect("测试台账 Delivered 故障集合锁不应中毒")
            .remove(&self.key);
    }
}

#[cfg(test)]
pub(crate) fn arm_delivered_write_fault_for_test(
    lattice_root: std::path::PathBuf,
    target_inbound_id: InboundId,
    failure_count: Option<usize>,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<()>,
    DeliveredWriteFaultGuard,
) {
    let (hit_tx, hit_rx) = tokio::sync::mpsc::unbounded_channel();
    let key = (lattice_root, target_inbound_id);
    if failure_count != Some(0) {
        TEST_DELIVERED_WRITE_FAULTS
            .lock()
            .expect("测试台账 Delivered 故障集合锁不应中毒")
            .insert(
                key.clone(),
                DeliveredWriteFault {
                    remaining_failures: failure_count,
                    hit_tx,
                },
            );
    }
    (hit_rx, DeliveredWriteFaultGuard { key })
}

#[cfg(test)]
pub(crate) fn arm_replace_gate_for_test(
    lattice_root: std::path::PathBuf,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    TEST_REPLACE_GATES
        .lock()
        .expect("测试台账替换闸门锁不应中毒")
        .insert(lattice_root, (entered_tx, release_rx, finished_tx));
    (entered_rx, release_tx, finished_rx)
}

#[cfg(test)]
pub(crate) fn arm_transient_write_error_for_test(
    lattice_root: std::path::PathBuf,
    target_inbound_id: InboundId,
) -> tokio::sync::oneshot::Receiver<()> {
    let (hit_tx, hit_rx) = tokio::sync::oneshot::channel();
    TEST_TRANSIENT_WRITE_ERRORS
        .lock()
        .expect("测试台账故障集合锁不应中毒")
        .insert(lattice_root, (target_inbound_id, hit_tx));
    hit_rx
}

/// 并发安全的单实例台账句柄：写入经异步互斥锁串行化，仅在磁盘原子替换成功后向内存快照短锁换入新 `Arc<LedgerData>`，读操作仅在短锁内克隆引用计数且不跨越 `.await` 或磁盘 I/O。
#[derive(Clone)]
pub(crate) struct Ledger {
    write_lock: Arc<Mutex<()>>,
    snapshot: Arc<std::sync::Mutex<Arc<LedgerData>>>,
    meta: Arc<LedgerMeta>,
}

impl Ledger {
    /// 打开或初始化台账，并对满足窗口清理条件的终态条目执行一次启动期滑动窗口清理。
    #[cfg(test)]
    pub(crate) async fn open_and_prune(
        layout: StateLayout,
        now: DateTime<Utc>,
        redelivery_window: chrono::Duration,
    ) -> Result<Self, LedgerError> {
        Self::open_and_prune_with_latch(
            layout,
            now,
            redelivery_window,
            LedgerPublicationLatch::new(),
        )
        .await
    }

    /// 绑定当前网关实例的发布门闩打开台账并执行启动期滑动窗口清理。
    pub(crate) async fn open_and_prune_with_latch(
        layout: StateLayout,
        now: DateTime<Utc>,
        redelivery_window: chrono::Duration,
        latch: LedgerPublicationLatch,
    ) -> Result<Self, LedgerError> {
        Self::open_and_prune_with_limit_and_latch(
            layout,
            now,
            redelivery_window,
            MAX_LEDGER_BYTES,
            latch,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn open_and_prune_with_limit(
        layout: StateLayout,
        now: DateTime<Utc>,
        redelivery_window: chrono::Duration,
        max_bytes: usize,
    ) -> Result<Self, LedgerError> {
        Self::open_and_prune_with_limit_and_latch(
            layout,
            now,
            redelivery_window,
            max_bytes,
            LedgerPublicationLatch::new(),
        )
        .await
    }

    async fn open_and_prune_with_limit_and_latch(
        layout: StateLayout,
        now: DateTime<Utc>,
        redelivery_window: chrono::Duration,
        max_bytes: usize,
        latch: LedgerPublicationLatch,
    ) -> Result<Self, LedgerError> {
        let layout_for_open = layout.clone();
        let latch_for_open = latch.clone();
        let data = tokio::task::spawn_blocking(move || {
            lattice_server::with_component_panic_scope(|| {
                let im_dir = open_im_state_dir(&layout_for_open)?;
                let existing = im_dir
                    .read(OsStr::new(LEDGER_FILE_NAME), Some(max_bytes))
                    .map_err(map_private_error)?;
                let mut data = match existing {
                    None => LedgerData::default(),
                    Some(bytes) => parse_ledger_bytes(&bytes)?,
                };

                if prune_expired_delivered(&mut data, now, redelivery_window) {
                    let bytes = serialize_checked_ledger_data(&data, max_bytes)?;
                    replace_ledger_guarded(&im_dir, &bytes, &latch_for_open)?;
                }
                Ok::<LedgerData, LedgerError>(data)
            })
        })
        .await
        .map_err(|_| LedgerError::Io("启动期台账读取阻塞任务异常中断".into()))??;

        Ok(Self {
            write_lock: Arc::new(Mutex::new(())),
            snapshot: Arc::new(std::sync::Mutex::new(Arc::new(data))),
            meta: Arc::new(LedgerMeta {
                layout,
                redelivery_window,
                max_bytes,
                latch,
            }),
        })
    }

    fn current_snapshot(&self) -> Arc<LedgerData> {
        let guard = self.snapshot.lock().expect("台账内存快照锁不应中毒");
        Arc::clone(&guard)
    }

    #[cfg(test)]
    pub(super) fn snapshot_data(&self) -> LedgerData {
        (*self.current_snapshot()).clone()
    }

    /// 查询指定对话当前绑定的会话身份。
    pub(crate) async fn bound_session(&self, chat: &ChatKey) -> Option<SessionId> {
        let snapshot = self.current_snapshot();
        snapshot.bindings.get(chat).copied()
    }

    /// 查询指定对话当前配置的 IANA 时区偏好。
    pub(crate) async fn chat_timezone(&self, chat: &ChatKey) -> Option<IanaTimeZone> {
        let snapshot = self.current_snapshot();
        snapshot.timezones.get(chat).cloned()
    }

    /// 查询指定入站事件在台账中的现有相位记录。
    pub(crate) async fn inbound_record(&self, id: &InboundId) -> Option<InboundRecord> {
        let snapshot = self.current_snapshot();
        snapshot.inbound.get(id).cloned()
    }

    /// 返回当前遗留的全部 `Registered` 与 `Accepted` 条目快照（按 `InboundId` 升序）。
    pub(crate) async fn pending_records(&self) -> Vec<(InboundId, InboundRecord)> {
        let snapshot = self.current_snapshot();
        let mut out = Vec::new();
        for (id, record) in &snapshot.inbound {
            match record {
                InboundRecord::Registered { .. } | InboundRecord::Accepted { .. } => {
                    out.push((id.clone(), record.clone()));
                }
                InboundRecord::Merged { .. }
                | InboundRecord::DeliveredTurn { .. }
                | InboundRecord::DeliveredReset { .. } => {}
            }
        }
        out
    }

    /// 整组原子登记新入站轮次：将首条 `primary` 记为 `Registered`，其余分片 `merged` 记为 `Merged`；
    /// 当 `bind_session` 为真时在同一次原子替换中写入对话绑定。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn register_turn(
        &self,
        primary: InboundId,
        merged: Vec<InboundId>,
        chat: ChatKey,
        session: SessionId,
        turn: TurnId,
        bind_session: bool,
        delivered_at: DateTime<Utc>,
    ) -> Result<(), LedgerError> {
        self.mutate(move |data| {
            let mut seen = BTreeSet::new();
            seen.insert(&primary);
            for id in &merged {
                if !seen.insert(id) {
                    return Err(LedgerError::Corrupt("整组登记包含重复的入站事件标识"));
                }
            }
            drop(seen);

            if data.inbound.contains_key(&primary)
                || merged.iter().any(|id| data.inbound.contains_key(id))
            {
                return Err(LedgerError::Corrupt(
                    "整组登记包含台账中已存在的入站事件标识",
                ));
            }

            if bind_session {
                data.bindings.insert(chat.clone(), session);
            }
            data.inbound.insert(
                primary,
                InboundRecord::Registered {
                    chat: chat.clone(),
                    session,
                    turn,
                },
            );
            for merged_id in merged {
                data.inbound.insert(
                    merged_id,
                    InboundRecord::Merged {
                        chat: chat.clone(),
                        session,
                        turn,
                        delivered_at,
                    },
                );
            }
            Ok(())
        })
        .await
    }

    /// 在同一次原子替换中清除指定对话的会话绑定，并将 `/new` 事件记为 `DeliveredReset`。
    pub(crate) async fn record_reset(
        &self,
        inbound_id: InboundId,
        chat: ChatKey,
        delivered_at: DateTime<Utc>,
    ) -> Result<(), LedgerError> {
        self.mutate(move |data| {
            data.bindings.remove(&chat);
            data.inbound.insert(
                inbound_id,
                InboundRecord::DeliveredReset { chat, delivered_at },
            );
            Ok(())
        })
        .await
    }

    /// 在同一次原子替换中设置或清除指定对话的时区偏好，并将该 `/timezone` 事件记为 `DeliveredReset`。
    pub(crate) async fn record_timezone(
        &self,
        inbound_id: InboundId,
        chat: ChatKey,
        timezone: Option<IanaTimeZone>,
        delivered_at: DateTime<Utc>,
    ) -> Result<(), LedgerError> {
        self.mutate(move |data| {
            match timezone {
                Some(tz) => {
                    data.timezones.insert(chat.clone(), tz);
                }
                None => {
                    data.timezones.remove(&chat);
                }
            }
            data.inbound.insert(
                inbound_id,
                InboundRecord::DeliveredReset { chat, delivered_at },
            );
            Ok(())
        })
        .await
    }

    /// 将已登记轮次推进到 `Accepted` 相位。
    pub(crate) async fn mark_accepted(&self, inbound_id: &InboundId) -> Result<(), LedgerError> {
        let key = inbound_id.clone();
        self.mutate(move |data| {
            let Some(current) = data.inbound.get(&key).cloned() else {
                return Err(LedgerError::Corrupt("推进 Accepted 时缺少原入站条目"));
            };
            match current {
                InboundRecord::Registered {
                    chat,
                    session,
                    turn,
                } => {
                    data.inbound.insert(
                        key,
                        InboundRecord::Accepted {
                            chat,
                            session,
                            turn,
                        },
                    );
                    Ok(())
                }
                InboundRecord::Accepted { .. } | InboundRecord::DeliveredTurn { .. } => Ok(()),
                InboundRecord::Merged { .. } => {
                    Err(LedgerError::Corrupt("已合并条目无法推进为 Accepted"))
                }
                InboundRecord::DeliveredReset { .. } => {
                    Err(LedgerError::Corrupt("重置条目无法推进为 Accepted"))
                }
            }
        })
        .await
    }

    /// 将 `Registered` 或 `Accepted` 轮次推进到 `Delivered` 终态。
    pub(crate) async fn mark_delivered(
        &self,
        inbound_id: &InboundId,
        delivered_at: DateTime<Utc>,
    ) -> Result<(), LedgerError> {
        let key = inbound_id.clone();
        self.mutate(move |data| {
            let Some(current) = data.inbound.get(&key).cloned() else {
                return Err(LedgerError::Corrupt("推进 Delivered 时缺少原入站条目"));
            };
            match current {
                InboundRecord::Registered {
                    chat,
                    session,
                    turn,
                }
                | InboundRecord::Accepted {
                    chat,
                    session,
                    turn,
                } => {
                    data.inbound.insert(
                        key,
                        InboundRecord::DeliveredTurn {
                            chat,
                            session,
                            turn,
                            delivered_at,
                        },
                    );
                    Ok(())
                }
                InboundRecord::Merged { .. }
                | InboundRecord::DeliveredTurn { .. }
                | InboundRecord::DeliveredReset { .. } => Ok(()),
            }
        })
        .await
    }

    async fn mutate<F>(&self, apply: F) -> Result<(), LedgerError>
    where
        F: FnOnce(&mut LedgerData) -> Result<(), LedgerError> + Send + 'static,
    {
        let write_guard = Arc::clone(&self.write_lock).lock_owned().await;
        let layout = self.meta.layout.clone();
        let redelivery_window = self.meta.redelivery_window;
        let max_bytes = self.meta.max_bytes;
        let latch = self.meta.latch.clone();
        let snapshot = Arc::clone(&self.snapshot);
        let base_snapshot = self.current_snapshot();
        tokio::task::spawn_blocking(move || {
            let _write_guard = write_guard;
            lattice_server::with_component_panic_scope(|| {
                let mut candidate = (*base_snapshot).clone();
                apply(&mut candidate)?;
                #[cfg(test)]
                let newly_delivered_ids: Vec<InboundId> = candidate
                    .inbound
                    .iter()
                    .filter_map(|(id, record)| {
                        let now_delivered = matches!(record, InboundRecord::DeliveredTurn { .. });
                        let prev_delivered = matches!(
                            base_snapshot.inbound.get(id),
                            Some(InboundRecord::DeliveredTurn { .. })
                        );
                        (now_delivered && !prev_delivered).then(|| id.clone())
                    })
                    .collect();
                drop(base_snapshot);
                let bytes = match serialize_checked_ledger_data(&candidate, max_bytes) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        // 长期运行累积接近大小上限时，先清理已过重投窗口的可回收条目再核验大小；
                        // 若仍超限则在原子替换前直接拒绝，绝不写出下次启动无法读取的超限台账文件。
                        prune_expired_delivered(&mut candidate, Utc::now(), redelivery_window);
                        serialize_checked_ledger_data(&candidate, max_bytes)?
                    }
                };
                #[cfg(test)]
                let mut _notify_finished_on_drop = NotifyOnDrop(None);
                #[cfg(test)]
                {
                    let maybe_fault_hit = {
                        let mut map = TEST_TRANSIENT_WRITE_ERRORS
                            .lock()
                            .expect("测试台账故障集合锁不应中毒");
                        if map
                            .get(layout.lattice_root())
                            .is_some_and(|(target_id, _)| candidate.inbound.contains_key(target_id))
                        {
                            map.remove(layout.lattice_root()).map(|(_, tx)| tx)
                        } else {
                            None
                        }
                    };
                    if let Some(hit_tx) = maybe_fault_hit {
                        let _ = hit_tx.send(());
                        return Err(LedgerError::Io("注入的临时台账写入故障".into()));
                    }
                    let maybe_delivered_fault_hit = {
                        let mut map = TEST_DELIVERED_WRITE_FAULTS
                            .lock()
                            .expect("测试台账 Delivered 故障集合锁不应中毒");
                        let mut hit = None;
                        for id in &newly_delivered_ids {
                            let key = (layout.lattice_root().to_path_buf(), id.clone());
                            let mut should_remove = false;
                            if let Some(entry) = map.get_mut(&key) {
                                match &mut entry.remaining_failures {
                                    Some(0) => {
                                        should_remove = true;
                                    }
                                    Some(rem) => {
                                        *rem -= 1;
                                        hit = Some(entry.hit_tx.clone());
                                        if *rem == 0 {
                                            should_remove = true;
                                        }
                                    }
                                    None => {
                                        hit = Some(entry.hit_tx.clone());
                                    }
                                }
                            }
                            if should_remove {
                                map.remove(&key);
                            }
                            if hit.is_some() {
                                break;
                            }
                        }
                        hit
                    };
                    if let Some(hit_tx) = maybe_delivered_fault_hit {
                        let _ = hit_tx.send(());
                        return Err(LedgerError::Io("注入的台账 Delivered 落盘写入故障".into()));
                    }
                    let maybe_gate = TEST_REPLACE_GATES
                        .lock()
                        .expect("测试台账替换闸门锁不应中毒")
                        .remove(layout.lattice_root());
                    if let Some((entered_tx, release_rx, finished_tx)) = maybe_gate {
                        _notify_finished_on_drop = NotifyOnDrop(Some(finished_tx));
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                    }
                }
                let im_dir = open_im_state_dir(&layout)?;
                replace_ledger_guarded(&im_dir, &bytes, &latch)?;
                let next_snapshot = Arc::new(candidate);
                let prev_snapshot = {
                    let mut guard = snapshot.lock().expect("台账内存快照锁不应中毒");
                    std::mem::replace(&mut *guard, next_snapshot)
                };
                drop(prev_snapshot);
                Ok::<(), LedgerError>(())
            })
        })
        .await
        .map_err(|_| LedgerError::Io("台账写入阻塞任务异常中断".into()))??;

        Ok(())
    }
}
