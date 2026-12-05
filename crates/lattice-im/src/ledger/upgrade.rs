// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! IM 台账只读格式查询与带备份的原子格式升级。

use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use lattice_ipc::{
    LocalError, LocalErrorKind, StoreBackupCleanupWarning, StoreFormatStatus,
    StoreUpgradeFailureStage, StoreUpgradePlan, StoreUpgradeReport, StoreUpgradeResult,
};
use lattice_store::{
    PrivateDirectory, PrivateFileError, StateLayout,
    durability::{fsync_dir, fsync_file},
};
use rustix::fs::{OFlags, RenameFlags, renameat_with};

use super::{
    IM_STATE_SUBDIR, LEDGER_FILE_NAME, LEDGER_VERSION, LedgerError, MAX_LEDGER_BYTES,
    extract_version, io_kind_label, map_private_error, migrations, parse_ledger_bytes,
    parse_strict_json_value, serialize_checked_ledger_data,
};

static NEXT_BACKUP_TEMP: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpgradeFaultPoint {
    BackupWrite,
    DirectorySyncAfterReplace,
    DirectorySyncRetry,
    OldBackupRemove,
}

#[cfg(test)]
std::thread_local! {
    static TEST_UPGRADE_FAULT: std::cell::RefCell<Option<UpgradeFaultPoint>> =
        const { std::cell::RefCell::new(None) };
    static TEST_UPGRADE_FAULTS: std::cell::RefCell<Vec<UpgradeFaultPoint>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(super) fn with_test_upgrade_faults<R>(
    faults: &[UpgradeFaultPoint],
    f: impl FnOnce() -> R,
) -> R {
    struct ClearGuard;
    impl Drop for ClearGuard {
        fn drop(&mut self) {
            TEST_UPGRADE_FAULTS.with(|slot| slot.borrow_mut().clear());
            TEST_UPGRADE_FAULT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_UPGRADE_FAULTS.with(|slot| *slot.borrow_mut() = faults.to_vec());
    let _guard = ClearGuard;
    f()
}

#[cfg(test)]
fn hit_fault(point: UpgradeFaultPoint) -> bool {
    TEST_UPGRADE_FAULTS.with(|slot| {
        let mut faults = slot.borrow_mut();
        if let Some(pos) = faults.iter().position(|p| *p == point) {
            faults.remove(pos);
            true
        } else {
            false
        }
    })
}

fn ledger_error_to_local(error: LedgerError) -> LocalError {
    LocalError::new(LocalErrorKind::StoreUnavailable, &error.to_string())
}

/// 纯只读查询 `<state-root>/lattice/im/ledger` 的格式状态，绝不创建缺失目录或修改文件。
pub fn query_ledger_format(layout: &StateLayout) -> lattice_ipc::Result<StoreFormatStatus> {
    query_impl(
        layout,
        migrations::MIN_UPGRADE_VERSION,
        migrations::REGISTRY,
        MAX_LEDGER_BYTES,
    )
}

/// 显式升级 `<state-root>/lattice/im/ledger`：先以 `RENAME_NOREPLACE` 写出 `0600` 同目录副本，
/// 转换并按当前版本完整校验后原子替换；成功后清理更早副本。
pub fn upgrade_ledger(layout: &StateLayout) -> lattice_ipc::Result<StoreUpgradeResult> {
    upgrade_impl(
        layout,
        migrations::MIN_UPGRADE_VERSION,
        migrations::REGISTRY,
        MAX_LEDGER_BYTES,
    )
}

#[cfg(test)]
pub(super) fn query_ledger_format_with_registry(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
    max_bytes: usize,
) -> lattice_ipc::Result<StoreFormatStatus> {
    query_impl(layout, min_version, registry, max_bytes)
}

#[cfg(test)]
pub(super) fn upgrade_ledger_with_registry(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
    max_bytes: usize,
) -> lattice_ipc::Result<StoreUpgradeResult> {
    upgrade_impl(layout, min_version, registry, max_bytes)
}

fn open_existing_im_dir(layout: &StateLayout) -> Result<Option<PrivateDirectory>, LedgerError> {
    let Some(lattice_dir) =
        PrivateDirectory::open(layout.lattice_root()).map_err(map_private_error)?
    else {
        return Ok(None);
    };
    lattice_dir
        .child(OsStr::new(IM_STATE_SUBDIR), false)
        .map_err(map_private_error)
}

fn query_impl(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
    max_bytes: usize,
) -> lattice_ipc::Result<StoreFormatStatus> {
    let Some(im_dir) = open_existing_im_dir(layout).map_err(ledger_error_to_local)? else {
        return Ok(StoreFormatStatus::NotInitialized);
    };
    let Some(bytes) = im_dir
        .read(OsStr::new(LEDGER_FILE_NAME), Some(max_bytes))
        .map_err(map_private_error)
        .map_err(ledger_error_to_local)?
    else {
        return Ok(StoreFormatStatus::NotInitialized);
    };
    let value = parse_strict_json_value(&bytes).map_err(ledger_error_to_local)?;
    let version = extract_version(&value).map_err(ledger_error_to_local)?;
    let im_dir_path = layout.lattice_root().join(IM_STATE_SUBDIR);
    match migrations::resolve_chain(registry, min_version, version, LEDGER_VERSION)
        .map_err(ledger_error_to_local)?
    {
        migrations::Chain::Current => Ok(StoreFormatStatus::Current { version }),
        migrations::Chain::HardCut(info) => Ok(StoreFormatStatus::HardCut { info }),
        migrations::Chain::NoMigrationPath(info) => Ok(StoreFormatStatus::NoMigrationPath { info }),
        migrations::Chain::Migrate(_) => {
            let plan = StoreUpgradePlan {
                from_version: version,
                to_version: LEDGER_VERSION,
                backup_path: backup_path(&im_dir_path, version),
                old_backups: old_backups(&im_dir_path, version).map_err(ledger_error_to_local)?,
            };
            match fs::symlink_metadata(&plan.backup_path) {
                Ok(_) => Ok(StoreFormatStatus::BackupExists { plan }),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(StoreFormatStatus::UpgradeAvailable { plan })
                }
                Err(err) => Err(LocalError::new(
                    LocalErrorKind::StoreUnavailable,
                    &format!(
                        "im/ledger：检查升级副本失败（{}）",
                        io_kind_label(err.kind())
                    ),
                )),
            }
        }
    }
}

fn upgrade_impl(
    layout: &StateLayout,
    min_version: u32,
    registry: &[migrations::VersionStep],
    max_bytes: usize,
) -> lattice_ipc::Result<StoreUpgradeResult> {
    let Some(im_dir) = open_existing_im_dir(layout).map_err(ledger_error_to_local)? else {
        return Err(LocalError::new(
            LocalErrorKind::StoreUnavailable,
            "im/ledger：台账文件不存在",
        ));
    };
    let Some(original_bytes) = im_dir
        .read(OsStr::new(LEDGER_FILE_NAME), Some(max_bytes))
        .map_err(map_private_error)
        .map_err(ledger_error_to_local)?
    else {
        return Err(LocalError::new(
            LocalErrorKind::StoreUnavailable,
            "im/ledger：台账文件不存在",
        ));
    };
    let mut value = parse_strict_json_value(&original_bytes).map_err(ledger_error_to_local)?;
    let from_version = extract_version(&value).map_err(ledger_error_to_local)?;
    match migrations::resolve_chain(registry, min_version, from_version, LEDGER_VERSION)
        .map_err(ledger_error_to_local)?
    {
        migrations::Chain::Current => Ok(StoreUpgradeResult::AlreadyCurrent {
            version: from_version,
        }),
        migrations::Chain::HardCut(info) => Ok(StoreUpgradeResult::HardCut { info }),
        migrations::Chain::NoMigrationPath(info) => {
            Ok(StoreUpgradeResult::NoMigrationPath { info })
        }
        migrations::Chain::Migrate(chain) => Ok(run_upgrade(
            layout,
            &im_dir,
            &original_bytes,
            &mut value,
            from_version,
            &chain,
            max_bytes,
        )),
    }
}

fn backup_path(im_dir_path: &Path, version: u32) -> PathBuf {
    im_dir_path.join(format!("{LEDGER_FILE_NAME}.v{version}.bak"))
}

fn parse_backup_version(name: &OsStr) -> Option<u32> {
    let digits = name
        .to_str()?
        .strip_prefix("ledger.v")?
        .strip_suffix(".bak")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let version: u32 = digits.parse().ok()?;
    (version.to_string() == digits).then_some(version)
}

fn old_backups(im_dir_path: &Path, from_version: u32) -> Result<Vec<PathBuf>, LedgerError> {
    let mut backups = Vec::new();
    let entries = fs::read_dir(im_dir_path).map_err(|err| {
        LedgerError::Io(format!("枚举旧副本失败（{}）", io_kind_label(err.kind())))
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            LedgerError::Io(format!(
                "读取旧副本目录项失败（{}）",
                io_kind_label(err.kind())
            ))
        })?;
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

fn before_commit(
    from_version: u32,
    failed_version: u32,
    stage: StoreUpgradeFailureStage,
    backup_path: Option<PathBuf>,
    reason: String,
) -> StoreUpgradeResult {
    StoreUpgradeResult::BeforeCommitFailed {
        from_version,
        to_version: LEDGER_VERSION,
        failed_version,
        stage,
        backup_path,
        reason,
        store: None,
    }
}

fn write_backup_file(
    im_dir_path: &Path,
    backup: &Path,
    from_version: u32,
    bytes: &[u8],
) -> Result<(), (Option<PathBuf>, String)> {
    match fs::symlink_metadata(backup) {
        Ok(_) => return Err((None, format!("已存在同名文件：{}", backup.display()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err((
                None,
                format!("检查升级副本失败（{}）", io_kind_label(err.kind())),
            ));
        }
    }

    let (temp_path, mut temp_file) = loop {
        let seq = NEXT_BACKUP_TEMP.fetch_add(1, Ordering::Relaxed);
        let candidate = im_dir_path.join(format!(
            ".{LEDGER_FILE_NAME}.v{from_version}.bak.{}.{seq}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err((
                    None,
                    format!("创建临时副本失败（{}）", io_kind_label(err.kind())),
                ));
            }
        }
    };

    let mut guard = TempFileGuard(Some(temp_path.clone()));
    #[cfg(test)]
    if hit_fault(UpgradeFaultPoint::BackupWrite) {
        return Err((None, "注入的临时副本写入故障".into()));
    }
    temp_file.write_all(bytes).map_err(|err| {
        (
            None,
            format!("写入临时副本失败（{}）", io_kind_label(err.kind())),
        )
    })?;
    temp_file.sync_all().map_err(|err| {
        (
            None,
            format!("刷盘临时副本失败（{}）", io_kind_label(err.kind())),
        )
    })?;
    drop(temp_file);
    fsync_file(&temp_path).map_err(|err| (None, format!("同步临时副本失败：{err}")))?;

    if let Err(err) = renameat_with(
        rustix::fs::CWD,
        &temp_path,
        rustix::fs::CWD,
        backup,
        RenameFlags::NOREPLACE,
    ) {
        let reason = if err == rustix::io::Errno::EXIST {
            format!("已存在同名文件：{}", backup.display())
        } else {
            let io_err = std::io::Error::from(err);
            format!("发布升级副本失败（{}）", io_kind_label(io_err.kind()))
        };
        return Err((None, reason));
    }
    guard.0 = None;

    fsync_dir(im_dir_path).map_err(|err| {
        (
            Some(backup.to_path_buf()),
            format!("副本已发布，但目录同步失败：{err}"),
        )
    })?;
    Ok(())
}

enum ReplaceUpgradeError {
    VersionChanged(Option<u32>),
    Private(PrivateFileError),
}

impl From<PrivateFileError> for ReplaceUpgradeError {
    fn from(value: PrivateFileError) -> Self {
        Self::Private(value)
    }
}

fn run_upgrade(
    layout: &StateLayout,
    im_dir: &PrivateDirectory,
    original_bytes: &[u8],
    value: &mut serde_json::Value,
    from_version: u32,
    chain: &[migrations::MigrationStep],
    max_bytes: usize,
) -> StoreUpgradeResult {
    use StoreUpgradeFailureStage::{Backup, PrepareTransaction, Transform, Validate};

    let im_dir_path = layout.lattice_root().join(IM_STATE_SUBDIR);
    let backup = backup_path(&im_dir_path, from_version);

    if let Err((published, reason)) =
        write_backup_file(&im_dir_path, &backup, from_version, original_bytes)
    {
        return before_commit(from_version, from_version, Backup, published, reason);
    }

    for step in chain {
        if let Err(detail) = (step.migrate)(value) {
            return before_commit(from_version, step.to, Transform, Some(backup), detail);
        }
    }

    let serialized_raw = match serde_json::to_vec_pretty(value) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            bytes
        }
        Err(_) => {
            return before_commit(
                from_version,
                LEDGER_VERSION,
                Validate,
                Some(backup),
                "序列化转换后的台账 JSON 失败".into(),
            );
        }
    };
    if serialized_raw.len() > max_bytes {
        return before_commit(
            from_version,
            LEDGER_VERSION,
            Validate,
            Some(backup),
            "台账文件超过 16 MiB 大小上限".into(),
        );
    }
    let validated = match parse_ledger_bytes(&serialized_raw) {
        Ok(data) => data,
        Err(err) => {
            return before_commit(
                from_version,
                LEDGER_VERSION,
                Validate,
                Some(backup),
                err.to_string(),
            );
        }
    };
    let canonical_bytes = match serialize_checked_ledger_data(&validated, max_bytes) {
        Ok(bytes) => bytes,
        Err(err) => {
            return before_commit(
                from_version,
                LEDGER_VERSION,
                Validate,
                Some(backup),
                err.to_string(),
            );
        }
    };
    if let Err(err) = parse_ledger_bytes(&canonical_bytes) {
        return before_commit(
            from_version,
            LEDGER_VERSION,
            Validate,
            Some(backup),
            err.to_string(),
        );
    }

    let replace_result: Result<(), ReplaceUpgradeError> = im_dir.replace_guarded(
        OsStr::new(LEDGER_FILE_NAME),
        &canonical_bytes,
        || {
            let current = im_dir
                .read(OsStr::new(LEDGER_FILE_NAME), Some(max_bytes))
                .map_err(ReplaceUpgradeError::Private)?;
            let Some(current_bytes) = current else {
                return Err(ReplaceUpgradeError::VersionChanged(None));
            };
            let current_version = parse_strict_json_value(&current_bytes)
                .and_then(|v| extract_version(&v))
                .ok();
            if current_version != Some(from_version) {
                return Err(ReplaceUpgradeError::VersionChanged(current_version));
            }
            Ok(())
        },
        |()| {},
    );

    #[cfg(test)]
    let replace_result =
        if replace_result.is_ok() && hit_fault(UpgradeFaultPoint::DirectorySyncAfterReplace) {
            Err(ReplaceUpgradeError::Private(
                PrivateFileError::DirectorySyncAfterReplace {
                    source: std::io::Error::other("injected directory sync failure after replace"),
                },
            ))
        } else {
            replace_result
        };

    match replace_result {
        Ok(()) => {
            let mut report = StoreUpgradeReport {
                from_version,
                to_version: LEDGER_VERSION,
                backup_path: backup,
                removed_old_backups: Vec::new(),
                cleanup_warnings: Vec::new(),
            };
            cleanup_backups(&im_dir_path, &mut report);
            StoreUpgradeResult::Upgraded { report }
        }
        Err(ReplaceUpgradeError::VersionChanged(found)) => before_commit(
            from_version,
            found.unwrap_or(from_version),
            PrepareTransaction,
            Some(backup),
            "升级前台账格式版本已变化，请重试".into(),
        ),
        Err(ReplaceUpgradeError::Private(PrivateFileError::DirectorySyncAfterReplace {
            ..
        })) => verify_after_sync_failure(&im_dir_path, layout, from_version, backup, max_bytes),
        Err(ReplaceUpgradeError::Private(err)) => before_commit(
            from_version,
            from_version,
            PrepareTransaction,
            Some(backup),
            map_private_error(err).to_string(),
        ),
    }
}

fn verify_after_sync_failure(
    im_dir_path: &Path,
    layout: &StateLayout,
    from_version: u32,
    backup_path: PathBuf,
    max_bytes: usize,
) -> StoreUpgradeResult {
    #[cfg(test)]
    let dir_sync = if hit_fault(UpgradeFaultPoint::DirectorySyncRetry) {
        Err("注入的核对目录同步故障".to_owned())
    } else {
        fsync_dir(im_dir_path).map_err(|err| format!("同步 im 目录失败：{err}"))
    };
    #[cfg(not(test))]
    let dir_sync = fsync_dir(im_dir_path).map_err(|err| format!("同步 im 目录失败：{err}"));

    if let Err(reason) = dir_sync {
        return StoreUpgradeResult::CommitOutcomeUnknown {
            from_version,
            to_version: LEDGER_VERSION,
            backup_path,
            reason,
            store: None,
        };
    }

    let bytes = match open_existing_im_dir(layout) {
        Ok(Some(im_dir)) => match im_dir
            .read(OsStr::new(LEDGER_FILE_NAME), Some(max_bytes))
            .map_err(map_private_error)
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return StoreUpgradeResult::CommitOutcomeUnknown {
                    from_version,
                    to_version: LEDGER_VERSION,
                    backup_path,
                    reason: "无法重读台账核对结果：台账文件不存在".into(),
                    store: None,
                };
            }
            Err(err) => {
                return StoreUpgradeResult::CommitOutcomeUnknown {
                    from_version,
                    to_version: LEDGER_VERSION,
                    backup_path,
                    reason: err.to_string(),
                    store: None,
                };
            }
        },
        Ok(None) => {
            return StoreUpgradeResult::CommitOutcomeUnknown {
                from_version,
                to_version: LEDGER_VERSION,
                backup_path,
                reason: "无法重读台账核对结果：im 状态目录不存在".into(),
                store: None,
            };
        }
        Err(err) => {
            return StoreUpgradeResult::CommitOutcomeUnknown {
                from_version,
                to_version: LEDGER_VERSION,
                backup_path,
                reason: err.to_string(),
                store: None,
            };
        }
    };

    match parse_ledger_bytes(&bytes) {
        Ok(_) => StoreUpgradeResult::CommitVerifiedUpgraded {
            from_version,
            to_version: LEDGER_VERSION,
            backup_path,
        },
        Err(LedgerError::UnsupportedVersion { found, .. }) if found == from_version => {
            StoreUpgradeResult::CommitVerifiedNotUpgraded {
                from_version,
                to_version: LEDGER_VERSION,
                backup_path,
            }
        }
        Err(err) => StoreUpgradeResult::CommitOutcomeUnknown {
            from_version,
            to_version: LEDGER_VERSION,
            backup_path,
            reason: err.to_string(),
            store: None,
        },
    }
}

fn cleanup_backups(im_dir_path: &Path, report: &mut StoreUpgradeReport) {
    let backups = match old_backups(im_dir_path, report.from_version) {
        Ok(backups) => backups,
        Err(err) => {
            report.cleanup_warnings.push(StoreBackupCleanupWarning {
                path: im_dir_path.to_path_buf(),
                reason: err.to_string(),
            });
            return;
        }
    };
    for path in backups {
        #[cfg(test)]
        let result = if hit_fault(UpgradeFaultPoint::OldBackupRemove) {
            Err(std::io::Error::other("injected old backup remove error"))
        } else {
            fs::remove_file(&path)
        };
        #[cfg(not(test))]
        let result = fs::remove_file(&path);
        match result {
            Ok(()) => report.removed_old_backups.push(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => report.cleanup_warnings.push(StoreBackupCleanupWarning {
                path,
                reason: format!("删除旧副本失败（{}）", io_kind_label(err.kind())),
            }),
        }
    }
    if report.removed_old_backups.is_empty() {
        return;
    }
    if let Err(err) = fsync_dir(im_dir_path) {
        report.cleanup_warnings.push(StoreBackupCleanupWarning {
            path: im_dir_path.to_path_buf(),
            reason: format!("清理副本后同步目录失败：{err}"),
        });
    }
}
