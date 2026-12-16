// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_conversation::{InvocationId, SessionId, TurnId};
use redb::{ReadableTable, TableDefinition};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;

pub(super) const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
pub(super) const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");
pub(super) const SESSION_SETTINGS: TableDefinition<&str, &[u8]> =
    TableDefinition::new("session_settings");
pub(super) const NODES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("nodes");
pub(super) const CONFIGS: TableDefinition<&str, &[u8]> = TableDefinition::new("configs");
pub(super) const TURN_INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("turn_index");
pub(super) const INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("invocation_index");
pub(super) const BLOBS: TableDefinition<&str, &[u8]> = TableDefinition::new("blobs");
pub(super) const BLOB_META: TableDefinition<&str, &[u8]> = TableDefinition::new("blob_meta");
pub(super) const SUBCALLS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("subcalls");
pub(super) const VERSION: u32 = 17;
/// redb 页缓存上限（32 MiB），防止图片大页在打开或运行期长期占满默认 1 GiB 读缓存。
pub(super) const CACHE_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn database_builder() -> redb::Builder {
    let mut builder = redb::Database::builder();
    builder.set_cache_size(CACHE_BYTES);
    builder
}

pub(super) fn attach_path<T>(path: &std::path::Path, result: Result<T>) -> Result<T> {
    result.map_err(|err| match err {
        StoreError::UnsupportedVersion {
            path: existing,
            table,
            key,
            found,
            supported,
        } if existing.as_os_str().is_empty() => StoreError::UnsupportedVersion {
            path: path.to_path_buf(),
            table,
            key,
            found,
            supported,
        },
        other => other,
    })
}

pub(super) fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_value(value)
        .map(|v| lattice_conversation::canonical_json(&v).into_bytes())
        .map_err(|_| invalid("record", "serialization failed"))
}
pub(super) fn encode<T: Serialize + DeserializeOwned>(value: &T) -> Result<Vec<u8>> {
    let mut out = VERSION.to_be_bytes().to_vec();
    out.extend(canonical(value)?);
    // 按最终记录（而非独立参数/结果）走同一解码路径，保留递归保护。
    // 编码失败仍是输入拒绝；persist 的未提交事务整体丢弃，不污染已存事实。
    decode::<T>("record", "candidate", &out)
        .map_err(|_| invalid("record", "encoded record exceeds decoding conditions"))?;
    Ok(out)
}
pub(super) fn split_version_header<'a>(
    table: &str,
    key: &str,
    bytes: &'a [u8],
) -> Result<(u32, &'a [u8])> {
    let head = bytes
        .get(..4)
        .ok_or_else(|| corrupt(table, key, "缺少记录版本头"))?;
    let version = u32::from_be_bytes(head.try_into().expect("版本头为四字节"));
    Ok((version, &bytes[4..]))
}

fn check_version(table: &str, key: &str, version: u32) -> Result<()> {
    if version != VERSION {
        return Err(StoreError::UnsupportedVersion {
            path: PathBuf::new(),
            table: table.into(),
            key: key.into(),
            found: version,
            supported: VERSION,
        });
    }
    Ok(())
}

pub(super) fn payload<'a>(table: &str, key: &str, bytes: &'a [u8]) -> Result<&'a [u8]> {
    let (version, payload) = split_version_header(table, key, bytes)?;
    check_version(table, key, version)?;
    Ok(payload)
}

pub(super) fn decode<T: DeserializeOwned + Serialize>(
    table: &str,
    key: &str,
    bytes: &[u8],
) -> Result<T> {
    decode_json(table, key, payload(table, key, bytes)?)
}

pub(super) fn decode_value(table: &str, key: &str, bytes: &[u8]) -> Result<serde_json::Value> {
    serde_json::from_slice(bytes).map_err(|_| corrupt(table, key, "记录编码无效"))
}

pub(super) fn decode_json<T: DeserializeOwned + Serialize>(
    table: &str,
    key: &str,
    bytes: &[u8],
) -> Result<T> {
    // 不回显 serde 错误，避免未知字段或枚举值泄露记录正文。
    let error = || corrupt(table, key, "记录编码无效");
    let wire = decode_value(table, key, bytes)?;
    let record: T = serde_json::from_slice(bytes).map_err(|_| error())?;
    let known = serde_json::to_value(&record).map_err(|_| error())?;
    if !retains_fields(&wire, &known) {
        return Err(error());
    }
    Ok(record)
}

pub(super) struct MetaVersion {
    pub kind_header: u32,
    pub version_header: u32,
    pub format_version: u32,
}

pub(super) fn read_meta_version(
    meta: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<MetaVersion> {
    let kind = meta
        .get("store_kind")?
        .ok_or_else(|| corrupt("meta", "store_kind", "缺少元信息"))?;
    let (kind_header, payload) = split_version_header("meta", "store_kind", kind.value())?;
    let kind: String = decode_json("meta", "store_kind", payload)?;
    if kind != "lattice-session" {
        return Err(corrupt("meta", "store_kind", "会话库身份不符"));
    }
    let version = meta
        .get("store_format_version")?
        .ok_or_else(|| corrupt("meta", "store_format_version", "缺少元信息"))?;
    let (version_header, payload) =
        split_version_header("meta", "store_format_version", version.value())?;
    let format_version = decode_json("meta", "store_format_version", payload)?;
    Ok(MetaVersion {
        kind_header,
        version_header,
        format_version,
    })
}

pub(super) fn decode_session_settings(key: &str, bytes: &[u8]) -> Result<SessionSettings> {
    let settings: SessionSettings = decode("session_settings", key, bytes)?;
    if canonical(&settings)? != payload("session_settings", key, bytes)? {
        return Err(corrupt(
            "session_settings",
            key,
            "noncanonical session settings",
        ));
    }
    Ok(settings)
}

// 复用类型的 Deserialize 不一定 deny_unknown_fields（包括内部 tag 缓冲后的结构）。
// 对照该类型实际序列化的字段树，拒绝被悄悄丢弃的字段；JSON 内容自身保留全部键。
fn retains_fields(wire: &serde_json::Value, known: &serde_json::Value) -> bool {
    use serde_json::Value;
    // 完整保留的子树（尤其是用户 JSON）无需解释字段名。
    if wire == known {
        return true;
    }
    match (wire, known) {
        (Value::Object(w), Value::Object(k)) => w.iter().all(|(name, value)| {
            k.get(name)
                .is_some_and(|expected| retains_fields(value, expected))
        }),
        (Value::Array(w), Value::Array(k)) => {
            w.len() == k.len() && w.iter().zip(k).all(|(w, k)| retains_fields(w, k))
        }
        _ => true,
    }
}

pub(super) fn node_key(session: SessionId, node: NodeId) -> [u8; 40] {
    let mut key = [0; 40];
    key[..32].copy_from_slice(session.to_string().as_bytes());
    key[32..].copy_from_slice(&node.0.to_be_bytes());
    key
}
pub(super) fn decode_node_key(key: &[u8]) -> Result<(SessionId, NodeId)> {
    if key.len() != 40 {
        return Err(corrupt("nodes", "key", "invalid key length"));
    }
    let id = std::str::from_utf8(&key[..32])
        .ok()
        .and_then(|s| SessionId::parse(s).ok())
        .ok_or_else(|| corrupt("nodes", "key", "invalid session key"))?;
    Ok((
        id,
        NodeId(u64::from_be_bytes(
            key[32..].try_into().expect("eight bytes"),
        )),
    ))
}
pub(super) fn config_key(digest: &[u8; 32]) -> String {
    hex_digest::encode_hex(digest)
}
pub(super) fn decode_config_key(key: &str) -> Result<[u8; 32]> {
    hex_digest::decode_hex(key).ok_or_else(|| corrupt("configs", "key", "invalid config digest"))
}
pub(super) fn blob_key(digest: &[u8; 32]) -> String {
    hex_digest::encode_hex(digest)
}
pub(super) fn decode_blob_key_in(table: &str, key: &str) -> Result<[u8; 32]> {
    hex_digest::decode_hex(key).ok_or_else(|| corrupt(table, "key", "图片摘要键格式无效"))
}
pub(super) fn encode_blob(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&VERSION.to_be_bytes());
    out.extend_from_slice(bytes);
    out
}
pub(super) fn decode_blob_meta(key: &str, bytes: &[u8]) -> Result<BlobMeta> {
    let meta: BlobMeta = decode("blob_meta", key, bytes)?;
    if canonical(&meta)? != payload("blob_meta", key, bytes)? {
        return Err(corrupt("blob_meta", key, "图片元数据编码非规范 JSON"));
    }
    if meta.byte_length == 0 || meta.byte_length > lattice_conversation::MAX_IMAGE_BYTES as u64 {
        return Err(corrupt("blob_meta", key, "图片元数据字节长度越界"));
    }
    Ok(meta)
}
pub(super) fn decode_verified_blob<'a>(
    path: &std::path::Path,
    key: &str,
    digest: &[u8; 32],
    value: &'a [u8],
) -> Result<(BlobMeta, &'a [u8])> {
    let raw = attach_path(path, payload("blobs", key, value))?;
    let image = lattice_conversation::ImageRef::from_bytes(raw)
        .map_err(|err| corrupt("blobs", key, &format!("图片载荷无效：{err}")))?;
    if &image.sha256 != digest {
        return Err(corrupt("blobs", key, "图片摘要与键不匹配"));
    }
    Ok((
        BlobMeta {
            media_type: image.media_type,
            byte_length: image.byte_length,
        },
        raw,
    ))
}
pub(super) fn table_error(e: redb::TableError) -> StoreError {
    match e {
        redb::TableError::Storage(e) => StoreError::Storage(e),
        _ => corrupt(
            "schema",
            "table",
            "missing table or incompatible table type",
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct BlobMeta {
    pub media_type: lattice_conversation::ImageMediaType,
    pub byte_length: u64,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct Records {
    // 局部工作集只保留节点范围末键，不为分配序号装载历史正文。
    pub node_tip: Option<NodeId>,
    pub sessions: BTreeMap<SessionId, SessionRecord>,
    pub session_settings: BTreeMap<SessionId, SessionSettings>,
    pub nodes: BTreeMap<(SessionId, NodeId), Node>,
    pub configs: BTreeMap<[u8; 32], StoredTurnConfig>,
    pub turn_index: BTreeMap<TurnId, NodeRef>,
    pub index: BTreeMap<InvocationId, InvocationIndexEntry>,
    pub blobs: BTreeMap<[u8; 32], BlobMeta>,
}

// 两种事务的 open_table 返回类型不同；宏共用固定的领域表读取。
macro_rules! load_records {
    ($tx:expr) => {{
        let meta = $tx.open_table(META).map_err(table_error)?;
        let version = read_meta_version(&meta)?;
        check_version("meta", "store_kind", version.kind_header)?;
        check_version("meta", "store_format_version", version.version_header)?;
        check_version("meta", "store_format_version", version.format_version)?;
        let mut r = Records::default();
        for entry in $tx.open_table(SESSIONS).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let id = SessionId::parse(k.value())
                .map_err(|_| corrupt("sessions", "key", "invalid session id"))?;
            r.sessions
                .insert(id, decode("sessions", k.value(), v.value())?);
        }
        for entry in $tx
            .open_table(SESSION_SETTINGS)
            .map_err(table_error)?
            .iter()?
        {
            let (key, value) = entry?;
            let id = SessionId::parse(key.value())
                .map_err(|_| corrupt("session_settings", "key", "invalid session id"))?;
            r.session_settings
                .insert(id, decode_session_settings(key.value(), value.value())?);
        }
        for entry in $tx.open_table(NODES).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let key = decode_node_key(k.value())?;
            r.nodes.insert(
                key,
                decode("nodes", &format!("{}/{}", key.0, key.1.0), v.value())?,
            );
        }
        for entry in $tx.open_table(CONFIGS).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let digest = decode_config_key(k.value())?;
            r.configs
                .insert(digest, decode("configs", k.value(), v.value())?);
        }
        for entry in $tx.open_table(TURN_INDEX).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let id = TurnId::parse(k.value())
                .map_err(|_| corrupt("turn_index", "key", "invalid turn id"))?;
            r.turn_index
                .insert(id, decode("turn_index", k.value(), v.value())?);
        }
        for entry in $tx.open_table(INDEX).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let id = InvocationId::parse(k.value())
                .map_err(|_| corrupt("invocation_index", "key", "invalid invocation id"))?;
            r.index
                .insert(id, decode("invocation_index", k.value(), v.value())?);
        }
        for entry in $tx.open_table(BLOB_META).map_err(table_error)?.iter()? {
            let (k, v) = entry?;
            let key_str = k.value();
            let digest = decode_blob_key_in("blob_meta", key_str)?;
            r.blobs
                .insert(digest, decode_blob_meta(key_str, v.value())?);
        }
        {
            use redb::ReadableTableMetadata;
            let table = $tx.open_table(SUBCALLS).map_err(table_error)?;
            let mut count = 0;
            for node in r.nodes.values_mut() {
                count += subcalls::load(&table, node)?;
            }
            if count != table.len()? {
                return Err(corrupt("subcalls", "len", "存在未归属到调用槽位的子调用"));
            }
            let blobs_table = $tx.open_table(BLOBS).map_err(table_error)?;
            if blobs_table.len()? != r.blobs.len() as u64 {
                return Err(corrupt("blobs", "len", "blobs 与 blob_meta 条目数量不一致"));
            }
        }
        Ok(r)
    }};
}
pub(super) fn load_read(tx: &redb::ReadTransaction) -> Result<Records> {
    load_records!(tx)
}
pub(super) fn load_write(tx: &redb::WriteTransaction) -> Result<Records> {
    load_records!(tx)
}

pub(super) fn initialize(tx: &redb::WriteTransaction) -> Result<()> {
    {
        let mut meta = tx.open_table(META).map_err(table_error)?;
        meta.insert(
            "store_kind",
            encode(&String::from("lattice-session"))?.as_slice(),
        )?;
        meta.insert("store_format_version", encode(&VERSION)?.as_slice())?;
    }
    tx.open_table(SESSIONS).map_err(table_error)?;
    tx.open_table(SESSION_SETTINGS).map_err(table_error)?;
    tx.open_table(NODES).map_err(table_error)?;
    tx.open_table(SUBCALLS).map_err(table_error)?;
    tx.open_table(CONFIGS).map_err(table_error)?;
    tx.open_table(TURN_INDEX).map_err(table_error)?;
    tx.open_table(INDEX).map_err(table_error)?;
    tx.open_table(BLOBS).map_err(table_error)?;
    tx.open_table(BLOB_META).map_err(table_error)?;
    Ok(())
}

pub(super) fn persist(
    tx: &redb::WriteTransaction,
    before: &Records,
    after: &Records,
) -> Result<()> {
    // 只发布改变的行；已关闭记录与树节点的不可变性由领域入口维护。
    {
        let mut t = tx.open_table(SESSIONS).map_err(table_error)?;
        for (k, v) in &after.sessions {
            if before.sessions.get(k) != Some(v) {
                t.insert(k.to_string().as_str(), encode(v)?.as_slice())?;
            }
        }
    }
    {
        let mut table = tx.open_table(SESSION_SETTINGS).map_err(table_error)?;
        for (key, value) in &after.session_settings {
            if before.session_settings.get(key) != Some(value) {
                table.insert(key.to_string().as_str(), encode(value)?.as_slice())?;
            }
        }
    }
    {
        let mut t = tx.open_table(NODES).map_err(table_error)?;
        for ((s, n), v) in &after.nodes {
            if before.nodes.get(&(*s, *n)) != Some(v) {
                t.insert(node_key(*s, *n).as_slice(), encode(v)?.as_slice())?;
            }
        }
    }
    {
        let mut t = tx.open_table(CONFIGS).map_err(table_error)?;
        for (k, v) in &after.configs {
            if before.configs.get(k) != Some(v) {
                let key = config_key(k);
                if t.get(key.as_str())?.is_none() {
                    t.insert(key.as_str(), encode(v)?.as_slice())?;
                }
            }
        }
    }
    {
        let mut t = tx.open_table(TURN_INDEX).map_err(table_error)?;
        for (k, v) in &after.turn_index {
            if before.turn_index.get(k) != Some(v) {
                t.insert(k.to_string().as_str(), encode(v)?.as_slice())?;
            }
        }
    }
    {
        let mut t = tx.open_table(INDEX).map_err(table_error)?;
        for (k, v) in &after.index {
            if before.index.get(k) != Some(v) {
                t.insert(k.to_string().as_str(), encode(v)?.as_slice())?;
            }
        }
    }
    Ok(())
}

pub(super) fn delete_draft(tx: &redb::WriteTransaction, session: SessionId) -> Result<()> {
    // 草稿清理只删这三张表中的单会话记录，不扩展成通用差量删除。
    let id = session.to_string();
    tx.open_table(SESSIONS)
        .map_err(table_error)?
        .remove(id.as_str())?;
    tx.open_table(NODES)
        .map_err(table_error)?
        .remove(node_key(session, NodeId(0)).as_slice())?;
    tx.open_table(SESSION_SETTINGS)
        .map_err(table_error)?
        .remove(id.as_str())?;
    Ok(())
}

#[cfg(test)]
pub(super) fn replace_all_for_test(tx: &redb::WriteTransaction, r: &Records) -> Result<()> {
    tx.open_table(SESSIONS)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    tx.open_table(SESSION_SETTINGS)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    tx.open_table(NODES)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    tx.open_table(CONFIGS)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    tx.open_table(TURN_INDEX)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    tx.open_table(INDEX)
        .map_err(table_error)?
        .retain(|_, _| false)?;
    persist(tx, &Records::default(), r)
}
