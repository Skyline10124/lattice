// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_store::durability::{fsync_dir, fsync_file};
use migrations::{JsonStoreSnapshot, MigrationStep};
use redb::{ReadableDatabase, ReadableTable, TableHandle};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardCutInfo {
    pub from_version: u32,
    pub to_version: u32,
    /// 触发硬切的目标版本号（例如 v12→v13 为硬切时记录 `13`）。
    pub cut_version: u32,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoMigrationPathInfo {
    pub found_version: u32,
    pub supported_version: u32,
    pub reason: NoMigrationReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoMigrationReason {
    /// 低于保留起点（`11`），按 ADR 0015 不补转换。
    BelowRetentionFloor { min_version: u32 },
    /// 高于当前二进制支持的格式版本（通常为回退旧二进制所致）。
    NewerThanSupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreFormatStatus {
    /// 库文件不存在（未初始化）。
    NotInitialized,
    /// 已是当前二进制支持的格式版本。
    Current { version: u32 },
    /// 存在从库中版本到当前版本的完整无硬切转换链。
    UpgradeAvailable(UpgradePlan),
    /// 有登记的转换，但目录中已有与升级前副本同名的文件（任何类型）；须先移走该文件才能升级。
    BackupExists(UpgradePlan),
    /// 转换链上存在维护者登记的硬切；无法自动转换，也不应写副本。
    HardCut(HardCutInfo),
    /// 没有可用转换链（低于保留起点 `11` 或高于当前二进制支持的版本）。
    NoMigrationPath(NoMigrationPathInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradePlan {
    pub from_version: u32,
    pub to_version: u32,
    /// 本次升级前将写出的副本路径（如 `<root>/lattice.redb.v11.bak`）。
    pub backup_path: PathBuf,
    /// 本次升级提交成功后将被自动删除的更早副本路径（按路径升序）。
    pub old_backups: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeOutcome {
    /// 库已是当前格式，直接返回，未写或删除副本（满足 ADR §5 重试安全）。
    AlreadyCurrent { version: u32 },
    /// 转换并提交成功，库已是当前格式。
    Upgraded(UpgradeReport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeReport {
    pub from_version: u32,
    pub to_version: u32,
    /// 本次升级前保留下来的副本路径。
    pub backup_path: PathBuf,
    /// 提交成功后已删除的更早副本路径（按路径升序）。
    pub removed_old_backups: Vec<PathBuf>,
    /// 提交已成功，但清理部分更早副本或同步目录失败时的非致命告警；不构成升级失败。
    pub cleanup_warnings: Vec<BackupCleanupFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupCleanupFailure {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeFailureStage {
    /// 写出副本临时文件、同步文件、原子替换或同步目录失败。
    Backup,
    /// 打开库、开启写事务、核查表结构或读取旧版记录失败（含锁内版本并发变化）。
    PrepareTransaction,
    /// 单步规范 JSON 转换函数报错。
    Transform,
    /// 提交前整库严格校验不通过。
    Validate,
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    /// 转换链上存在硬切；不写副本，库的记录与格式版本不变。
    #[error(
        "会话库 {path} 从格式版本 {} 升到 {} 在版本 {} 存在硬切：{}",
        .info.from_version,
        .info.to_version,
        .info.cut_version,
        .info.reason
    )]
    HardCut { path: PathBuf, info: HardCutInfo },

    /// 没有可用转换链（低于保留起点 `11` 或高于当前支持版本）；不写副本。
    #[error(
        "会话库 {path} 的格式版本 {} 没有到 {} 的转换链（{:?}）",
        .info.found_version,
        .info.supported_version,
        .info.reason
    )]
    NoMigrationPath {
        path: PathBuf,
        info: NoMigrationPathInfo,
    },

    /// 提交前失败：事务确定未提交，库记录与版本保持原样，未删除任何副本。
    #[error("升级会话库 {path} 提交前失败（阶段 {stage:?}，版本 {failed_version}）：{detail}")]
    BeforeCommit {
        path: PathBuf,
        from_version: u32,
        to_version: u32,
        /// 失败对应的版本号：备份/预读阶段为 `from_version`，单步转换为该步目标版本，严格校验为 `to_version`。
        failed_version: u32,
        stage: UpgradeFailureStage,
        /// 副本已发布时携带路径；若发布前失败则为 `None`。
        backup_path: Option<PathBuf>,
        detail: String,
        #[source]
        source: Option<Box<StoreError>>,
    },

    /// 提交返回错误：结果不确定（除 `TransactionPoisoned` 外事务可能已持久）。
    /// 底层 redb 句柄在返回前已释放，未删除任何副本。
    #[error(
        "升级会话库 {path} 提交返回错误（{kind:?}），结果不确定；备份位于 {backup_path}：{source}"
    )]
    CommitUncertain {
        path: PathBuf,
        from_version: u32,
        to_version: u32,
        backup_path: PathBuf,
        kind: CommitFailureKind,
        #[source]
        source: redb::CommitError,
    },

    /// 既有存储错误：复用 `StoreError::NotInitialized`、`StoreError::LegacyStores`、
    /// 锁冲突（`DatabaseAlreadyOpen`）、非 redb 文件、元信息损坏等；未写也未删副本。
    #[error("会话库存储错误：{0}")]
    Store(#[from] StoreError),
}

/// 仅读取元信息；未干净关闭时由 redb 恢复后查询。
pub fn query_store_format(layout: &StateLayout) -> Result<StoreFormatStatus> {
    query_impl(
        layout,
        migrations::MIN_UPGRADE_VERSION,
        migrations::REGISTRY,
    )
}

fn query_impl(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
) -> Result<StoreFormatStatus> {
    let layout = match open::resolve_existing_store(layout) {
        Ok(layout) => layout,
        Err(StoreError::NotInitialized { .. }) => return Ok(StoreFormatStatus::NotInitialized),
        Err(error) => return Err(error),
    };
    let path = layout.lattice_root().join("lattice.redb");
    let version = inspect_store_version(&path)?;
    match migrations::resolve_chain(registry, min_version, version, codec::VERSION)? {
        migrations::Chain::Current => Ok(StoreFormatStatus::Current { version }),
        migrations::Chain::HardCut(info) => Ok(StoreFormatStatus::HardCut(info)),
        migrations::Chain::NoMigrationPath(info) => Ok(StoreFormatStatus::NoMigrationPath(info)),
        migrations::Chain::Migrate(_) => {
            let plan = UpgradePlan {
                from_version: version,
                to_version: codec::VERSION,
                backup_path: backup_path(&path, version),
                old_backups: old_backups(&path, version)?,
            };
            match fs::symlink_metadata(&plan.backup_path) {
                Ok(_) => Ok(StoreFormatStatus::BackupExists(plan)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    Ok(StoreFormatStatus::UpgradeAvailable(plan))
                }
                Err(e) => Err(open::io("检查升级副本", &plan.backup_path, e)),
            }
        }
    }
}

fn meta_version(meta: &impl redb::ReadableTable<&'static str, &'static [u8]>) -> Result<u32> {
    let meta = codec::read_meta_version(meta)?;
    for (key, header) in [
        ("store_kind", meta.kind_header),
        ("store_format_version", meta.version_header),
    ] {
        if header != meta.format_version {
            return Err(corrupt("meta", key, "版本头与库格式版本不一致"));
        }
    }
    Ok(meta.format_version)
}

fn inspect_store_version(path: &Path) -> Result<u32> {
    match codec::database_builder().open_read_only(path) {
        Ok(db) => {
            let read = db.begin_read()?;
            meta_version(&read.open_table(codec::META).map_err(codec::table_error)?)
        }
        Err(redb::DatabaseError::RepairAborted) => {
            let db = codec::database_builder().open(path)?;
            let read = db.begin_read()?;
            meta_version(&read.open_table(codec::META).map_err(codec::table_error)?)
        }
        Err(error) => Err(error.into()),
    }
}

/// 显式升级会话库；提交结果不明时释放句柄并保留副本。
pub fn upgrade_store(layout: &StateLayout) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    upgrade_impl(
        layout,
        migrations::MIN_UPGRADE_VERSION,
        migrations::REGISTRY,
    )
}

fn upgrade_impl(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    let layout = open::resolve_existing_store(layout)?;
    let path = layout.lattice_root().join("lattice.redb");
    let version = inspect_store_version(&path)?;
    match migrations::resolve_chain(registry, min_version, version, codec::VERSION)? {
        migrations::Chain::Current => Ok(UpgradeOutcome::AlreadyCurrent { version }),
        migrations::Chain::HardCut(info) => Err(UpgradeError::HardCut { path, info }),
        migrations::Chain::NoMigrationPath(info) => {
            Err(UpgradeError::NoMigrationPath { path, info })
        }
        migrations::Chain::Migrate(chain) => run_upgrade(&path, version, &chain),
    }
}

#[cfg(test)]
pub(super) fn query_store_format_with_registry(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
) -> Result<StoreFormatStatus> {
    query_impl(layout, min_version, registry)
}

#[cfg(test)]
pub(super) fn upgrade_store_with_registry(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    upgrade_impl(layout, min_version, registry)
}

fn backup_path(path: &Path, version: u32) -> PathBuf {
    path.with_file_name(format!("lattice.redb.v{version}.bak"))
}

fn parse_backup_version(name: &OsStr) -> Option<u32> {
    let digits = name
        .to_str()?
        .strip_prefix("lattice.redb.v")?
        .strip_suffix(".bak")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let version: u32 = digits.parse().ok()?;
    (version.to_string() == digits).then_some(version)
}

fn old_backups(path: &Path, from_version: u32) -> Result<Vec<PathBuf>> {
    let parent = path.parent().expect("已规范化库路径包含父目录");
    let mut backups = Vec::new();
    for entry in fs::read_dir(parent).map_err(|e| open::io("枚举旧副本", parent, e))? {
        let entry = entry.map_err(|e| open::io("读取旧副本目录项", parent, e))?;
        if parse_backup_version(&entry.file_name()).is_some_and(|v| v != from_version) {
            backups.push(entry.path());
        }
    }
    backups.sort();
    Ok(backups)
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

// 错误中的副本位置只在原子发布成功后设置，与临时文件守卫的所有权一起转移。
struct UpgradeAttempt<'a> {
    path: &'a Path,
    from_version: u32,
    backup_path: Option<PathBuf>,
}

impl UpgradeAttempt<'_> {
    fn failure(
        &self,
        stage: UpgradeFailureStage,
        failed_version: u32,
        detail: String,
        source: Option<StoreError>,
    ) -> UpgradeError {
        UpgradeError::BeforeCommit {
            path: self.path.to_path_buf(),
            from_version: self.from_version,
            to_version: codec::VERSION,
            failed_version,
            stage,
            backup_path: self.backup_path.clone(),
            detail,
            source: source.map(Box::new),
        }
    }

    fn store_error(
        &self,
        stage: UpgradeFailureStage,
        failed_version: u32,
        source: StoreError,
    ) -> UpgradeError {
        self.failure(stage, failed_version, source.to_string(), Some(source))
    }
}

fn locked_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| open::io("打开升级库文件", path, e))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(StoreError::Database(
                redb::DatabaseError::DatabaseAlreadyOpen,
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(open::io("独占升级库文件", path, error));
        }
    }
    let meta = file
        .metadata()
        .map_err(|e| open::io("核对升级库文件", path, e))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(corrupt(
            "layout",
            "lattice.redb",
            "升级库必须是非空普通文件",
        ));
    }
    Ok(file)
}

fn copy_backup(file: &File, path: &Path, temp_path: &Path) -> Result<()> {
    let mut target = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(temp_path)
        .map_err(|e| open::io("创建临时副本", temp_path, e))?;
    #[cfg(test)]
    if hit(FaultPoint::UpgradeBackupWrite) {
        return Err(open::io("写入临时副本", temp_path, injected_io()));
    }
    let mut buffer = [0; 64 * 1024];
    let mut offset = 0;
    loop {
        let count = file
            .read_at(&mut buffer, offset)
            .map_err(|e| open::io("读取升级前快照", path, e))?;
        if count == 0 {
            break;
        }
        target
            .write_all(&buffer[..count])
            .map_err(|e| open::io("写入临时副本", temp_path, e))?;
        offset += count as u64;
    }
    Ok(())
}

pub(super) struct MigrationContext<'a> {
    tx: &'a redb::WriteTransaction,
    from_version: u32,
}

impl<'a> MigrationContext<'a> {
    #[cfg(test)]
    pub(super) fn for_test(tx: &'a redb::WriteTransaction, from_version: u32) -> Self {
        Self { tx, from_version }
    }

    /// 流式扫描旧版 `blobs` 表，核验键格式、版本头、长度、魔数与 SHA-256，产出 `blob_meta` JSON 映射。
    pub(super) fn scan_blobs_meta(
        &self,
    ) -> std::result::Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
        let mut out = std::collections::BTreeMap::new();
        let blobs = self
            .tx
            .open_table(codec::BLOBS)
            .map_err(|err| format!("打开旧版 blobs 表失败：{err}"))?;
        for entry in blobs
            .iter()
            .map_err(|err| format!("遍历旧版 blobs 表失败：{err}"))?
        {
            let (key, value) = entry.map_err(|err| format!("读取旧版 blobs 条目失败：{err}"))?;
            let key_str = key.value();
            let digest = codec::decode_blob_key_in("blobs", key_str).map_err(|e| e.to_string())?;
            let raw = old_payload("blobs", key_str, value.value(), self.from_version)
                .map_err(|e| e.to_string())?;
            let image = lattice_conversation::ImageRef::from_bytes(raw)
                .map_err(|err| format!("旧版 blobs/{key_str} 图片载荷无效：{err}"))?;
            if image.sha256 != digest {
                return Err(format!("旧版 blobs/{key_str} 图片摘要与键不匹配"));
            }
            let meta = codec::BlobMeta {
                media_type: image.media_type,
                byte_length: image.byte_length,
            };
            let json =
                serde_json::to_value(meta).map_err(|err| format!("序列化图片元数据失败：{err}"))?;
            out.insert(key_str.to_owned(), json);
        }
        Ok(out)
    }
}

fn check_tables(tx: &redb::WriteTransaction, from_version: u32) -> Result<()> {
    let names: BTreeSet<_> = tx
        .list_tables()?
        .map(|table| table.name().to_owned())
        .collect();
    for name in [
        "meta",
        "sessions",
        "session_settings",
        "nodes",
        "configs",
        "turn_index",
        "invocation_index",
        "blobs",
    ] {
        if !names.contains(name) {
            return Err(corrupt("schema", name, "缺少必需表"));
        }
    }
    for (name, since) in [("blob_meta", 13), ("subcalls", 17)] {
        if from_version >= since && !names.contains(name) {
            return Err(corrupt("schema", name, "缺少必需表"));
        }
        if from_version < since && names.contains(name) {
            return Err(corrupt("schema", name, "旧版会话库不应包含此表"));
        }
    }
    Ok(())
}

fn old_payload<'a>(table: &str, key: &str, bytes: &'a [u8], from_version: u32) -> Result<&'a [u8]> {
    let (version, payload) = codec::split_version_header(table, key, bytes)?;
    if version != from_version {
        return Err(corrupt(table, key, "记录版本头与升级起始版本不一致"));
    }
    Ok(payload)
}

fn load_snapshot(tx: &redb::WriteTransaction, from_version: u32) -> Result<JsonStoreSnapshot> {
    macro_rules! read {
        ($definition:expr) => {{
            let mut values = std::collections::BTreeMap::new();
            let table = tx.open_table($definition).map_err(codec::table_error)?;
            for entry in table.iter()? {
                let (key, value) = entry?;
                let label = format!("{:?}", key.value());
                let bytes = old_payload($definition.name(), &label, value.value(), from_version)?;
                values.insert(
                    key.value().to_owned(),
                    codec::decode_value($definition.name(), &label, bytes)?,
                );
            }
            values
        }};
    }
    Ok(JsonStoreSnapshot {
        sessions: read!(codec::SESSIONS),
        session_settings: read!(codec::SESSION_SETTINGS),
        nodes: read!(codec::NODES),
        subcalls: if from_version >= 17 {
            read!(codec::SUBCALLS)
        } else {
            Default::default()
        },
        configs: read!(codec::CONFIGS),
        turn_index: read!(codec::TURN_INDEX),
        invocation_index: read!(codec::INDEX),
        blob_meta: if from_version >= 13 {
            read!(codec::BLOB_META)
        } else {
            std::collections::BTreeMap::new()
        },
    })
}

fn write_snapshot(tx: &redb::WriteTransaction, snapshot: &JsonStoreSnapshot) -> Result<()> {
    macro_rules! write {
        ($definition:expr, $values:expr, $key:ident) => {{
            let mut table = tx.open_table($definition).map_err(codec::table_error)?;
            table.retain(|_, _| false)?;
            for (key, value) in $values {
                let mut bytes = codec::VERSION.to_be_bytes().to_vec();
                bytes.extend(lattice_conversation::canonical_json(value).into_bytes());
                table.insert(key.$key(), bytes.as_slice())?;
            }
        }};
    }
    write!(codec::SESSIONS, &snapshot.sessions, as_str);
    write!(codec::SESSION_SETTINGS, &snapshot.session_settings, as_str);
    write!(codec::NODES, &snapshot.nodes, as_slice);
    write!(codec::SUBCALLS, &snapshot.subcalls, as_slice);
    write!(codec::CONFIGS, &snapshot.configs, as_str);
    write!(codec::TURN_INDEX, &snapshot.turn_index, as_str);
    write!(codec::INDEX, &snapshot.invocation_index, as_str);
    write!(codec::BLOB_META, &snapshot.blob_meta, as_str);
    Ok(())
}

fn rewrite_meta_and_blobs(tx: &redb::WriteTransaction, from_version: u32) -> Result<()> {
    {
        let mut meta = tx.open_table(codec::META).map_err(codec::table_error)?;
        meta.insert(
            "store_kind",
            codec::encode(&String::from("lattice-session"))?.as_slice(),
        )?;
        meta.insert(
            "store_format_version",
            codec::encode(&codec::VERSION)?.as_slice(),
        )?;
    }
    let mut blobs = tx.open_table(codec::BLOBS).map_err(codec::table_error)?;
    // 只收集键；每次持有一张图片的原始字节，不把图片纳入整库 JSON 快照。
    let mut keys = Vec::new();
    for entry in blobs.iter()? {
        let (key, _) = entry?;
        keys.push(key.value().to_owned());
    }
    for key in keys {
        let bytes = {
            let value = blobs.get(key.as_str())?.expect("同一写事务内图片键仍存在");
            codec::encode_blob(old_payload("blobs", &key, value.value(), from_version)?)
        };
        blobs.insert(key.as_str(), bytes.as_slice())?;
    }
    Ok(())
}

fn run_upgrade(
    path: &Path,
    from_version: u32,
    chain: &[MigrationStep],
) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    use UpgradeFailureStage::{Backup, PrepareTransaction, Transform, Validate};
    let mut attempt = UpgradeAttempt {
        path,
        from_version,
        backup_path: None,
    };
    let parent = path.parent().expect("已规范化库路径包含父目录");
    let backup = backup_path(path, from_version);
    let temp = path.with_file_name(format!(".lattice.redb.v{from_version}.bak.tmp"));
    let file = locked_file(path)?;
    match fs::symlink_metadata(&backup) {
        Ok(_) => {
            return Err(attempt.failure(
                Backup,
                from_version,
                format!("已存在同名文件：{}", backup.display()),
                None,
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(attempt.store_error(
                Backup,
                from_version,
                open::io("检查升级副本", &backup, e),
            ));
        }
    }
    // 槽位先于临时文件守卫声明，确保开库成功后的早退先持锁清理临时副本，再释放锁。
    let mut db_slot = None;
    let mut guard = TempFileGuard(Some(temp.clone()));
    copy_backup(&file, path, &temp).map_err(|e| attempt.store_error(Backup, from_version, e))?;
    // 同一文件句柄接管独占锁，复制、版本复核与提交之间没有释放锁的窗口。
    let db = db_slot.insert(
        codec::database_builder()
            .create_file(file)
            .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e.into()))?,
    );
    let mut tx = db
        .begin_write()
        .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e.into()))?;
    tx.set_durability(redb::Durability::Immediate)
        .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e.into()))?;
    let locked_version = (|| -> Result<u32> {
        let version = meta_version(&tx.open_table(codec::META).map_err(codec::table_error)?)?;
        if version == from_version {
            check_tables(&tx, from_version)?;
        }
        Ok(version)
    })()
    .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e))?;
    if locked_version != from_version {
        return Err(attempt.failure(
            PrepareTransaction,
            locked_version,
            "升级前库格式版本已变化，请重试".into(),
            None,
        ));
    }
    fsync_file(&temp).map_err(|e| attempt.store_error(Backup, from_version, e.into()))?;
    rustix::fs::renameat(rustix::fs::CWD, &temp, rustix::fs::CWD, &backup).map_err(|e| {
        attempt.store_error(
            Backup,
            from_version,
            open::io("发布升级副本", &backup, e.into()),
        )
    })?;
    guard.0 = None;
    attempt.backup_path = Some(backup.clone());
    fsync_dir(parent).map_err(|e| {
        attempt.failure(
            Backup,
            from_version,
            format!("副本已发布，但目录同步失败：{e}"),
            Some(e.into()),
        )
    })?;

    let mut snapshot = load_snapshot(&tx, from_version)
        .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e))?;
    let migration_ctx = MigrationContext {
        tx: &tx,
        from_version,
    };
    for step in chain {
        (step.migrate)(&mut snapshot, &migration_ctx)
            .map_err(|detail| attempt.failure(Transform, step.to, detail, None))?;
    }
    write_snapshot(&tx, &snapshot)
        .map_err(|e| attempt.store_error(Transform, codec::VERSION, e))?;
    drop(snapshot);
    rewrite_meta_and_blobs(&tx, from_version)
        .map_err(|e| attempt.store_error(PrepareTransaction, from_version, e))?;
    let records = codec::attach_path(path, codec::load_write(&tx))
        .map_err(|e| attempt.store_error(Validate, codec::VERSION, e))?;
    validate::records(&records).map_err(|e| attempt.store_error(Validate, codec::VERSION, e))?;
    drop(records);

    let committed = commit_transaction(tx);
    drop(db_slot);
    if let Err(source) = committed {
        let kind = commit_failure_kind(&source);
        return Err(UpgradeError::CommitUncertain {
            path: path.to_path_buf(),
            from_version,
            to_version: codec::VERSION,
            backup_path: backup,
            kind,
            source,
        });
    }
    let mut report = UpgradeReport {
        from_version,
        to_version: codec::VERSION,
        backup_path: backup,
        removed_old_backups: Vec::new(),
        cleanup_warnings: Vec::new(),
    };
    cleanup_backups(path, &mut report);
    Ok(UpgradeOutcome::Upgraded(report))
}

fn cleanup_backups(path: &Path, report: &mut UpgradeReport) {
    let parent = path.parent().expect("已规范化库路径包含父目录");
    let backups = match old_backups(path, report.from_version) {
        Ok(backups) => backups,
        Err(error) => {
            report.cleanup_warnings.push(BackupCleanupFailure {
                path: parent.to_path_buf(),
                reason: error.to_string(),
            });
            return;
        }
    };
    for path in backups {
        #[cfg(test)]
        let result = if hit(FaultPoint::UpgradeOldBackupRemove) {
            Err(injected_io())
        } else {
            fs::remove_file(&path)
        };
        #[cfg(not(test))]
        let result = fs::remove_file(&path);
        match result {
            Ok(()) => report.removed_old_backups.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => report.cleanup_warnings.push(BackupCleanupFailure {
                path,
                reason: format!("删除旧副本失败：{error}"),
            }),
        }
    }
    if report.removed_old_backups.is_empty() {
        return;
    }
    if let Err(error) = fsync_dir(parent) {
        report.cleanup_warnings.push(BackupCleanupFailure {
            path: parent.to_path_buf(),
            reason: format!("清理副本后同步目录失败：{error}"),
        });
    }
}
