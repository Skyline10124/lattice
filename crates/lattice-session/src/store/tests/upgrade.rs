// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;

#[test]
fn query_and_upgrade_handle_missing_legacy_busy_and_unmigratable_versions() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    assert_eq!(
        query_store_format(&layout).unwrap(),
        StoreFormatStatus::NotInitialized
    );
    assert!(matches!(
        upgrade_store(&layout),
        Err(UpgradeError::Store(StoreError::NotInitialized { .. }))
    ));
    assert!(
        !layout.lattice_root().exists(),
        "查询和升级不得创建状态目录"
    );
    let legacy = layout.projects_dir().join("p1/invocations.git");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(
        layout.lattice_root().join("sessions.git"),
        "旧式库".as_bytes(),
    )
    .unwrap();
    assert!(
        matches!(query_store_format(&layout), Err(StoreError::LegacyStores { paths }) if paths.len() == 2)
    );
    assert!(
        matches!(upgrade_store(&layout), Err(UpgradeError::Store(StoreError::LegacyStores { paths })) if paths.len() == 2)
    );

    let (_dir, layout, db) = store();
    assert!(matches!(
        query_store_format(&layout),
        Err(StoreError::Database(
            redb::DatabaseError::DatabaseAlreadyOpen
        ))
    ));
    assert!(matches!(
        upgrade_store(&layout),
        Err(UpgradeError::Store(StoreError::Database(
            redb::DatabaseError::DatabaseAlreadyOpen
        )))
    ));
    drop(db);
    for (version, reason) in [
        (
            10,
            NoMigrationReason::BelowRetentionFloor { min_version: 11 },
        ),
        (VERSION + 1, NoMigrationReason::NewerThanSupported),
    ] {
        rewrite_meta(&layout, version);
        let path = layout.lattice_root().join("lattice.redb");
        let before = raw_records(&path);
        let info = NoMigrationPathInfo {
            found_version: version,
            supported_version: VERSION,
            reason,
        };
        assert_eq!(
            query_store_format(&layout).unwrap(),
            StoreFormatStatus::NoMigrationPath(info)
        );
        assert!(
            matches!(upgrade_store(&layout), Err(UpgradeError::NoMigrationPath { info: found, .. }) if found == info)
        );
        assert_eq!(
            raw_records(&path),
            before,
            "无转换链时库的记录与格式版本不变"
        );
        assert!(
            !layout
                .lattice_root()
                .join(format!("lattice.redb.v{version}.bak"))
                .exists()
        );
    }
}

#[test]
fn current_version_query_and_idempotent_upgrade() {
    let (_dir, layout, db) = store();
    drop(db);
    let path = layout.lattice_root().join("lattice.redb");
    let before = raw_records(&path);
    let old_backup = layout.lattice_root().join("lattice.redb.v10.bak");
    fs::write(&old_backup, "保留副本".as_bytes()).unwrap();
    assert_eq!(
        query_store_format(&layout).unwrap(),
        StoreFormatStatus::Current { version: VERSION }
    );
    assert_eq!(
        upgrade_store(&layout).unwrap(),
        UpgradeOutcome::AlreadyCurrent { version: VERSION }
    );
    assert_eq!(
        raw_records(&path),
        before,
        "已是当前格式时库的记录与格式版本不变"
    );
    assert_eq!(fs::read(old_backup).unwrap(), "保留副本".as_bytes());
    assert!(
        !layout
            .lattice_root()
            .join(format!("lattice.redb.v{VERSION}.bak"))
            .exists()
    );
}

fn rewrite_meta(layout: &StateLayout, version: u32) {
    let db = redb::Database::open(layout.lattice_root().join("lattice.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut meta = tx.open_table(META).unwrap();
        for (key, value) in [
            ("store_kind", json!("lattice-session")),
            ("store_format_version", json!(version)),
        ] {
            let mut bytes = version.to_be_bytes().to_vec();
            bytes.extend(canonical(&value).unwrap());
            meta.insert(key, bytes.as_slice()).unwrap();
        }
    }
    tx.commit().unwrap();
}

use super::super::migrations::{JsonStoreSnapshot, VersionStep, VersionTransition};
use super::super::upgrade::{
    MigrationContext, query_store_format_with_registry, upgrade_store_with_registry,
};
use redb::ReadableDatabase;
use std::collections::BTreeMap;

const OLD: u32 = VERSION - 2;
const MID: u32 = VERSION - 1;
const CHAIN: &[VersionStep] = &[
    VersionStep {
        from: OLD,
        to: MID,
        transition: VersionTransition::Migrate(first_step),
    },
    VersionStep {
        from: MID,
        to: VERSION,
        transition: VersionTransition::Migrate(last_step),
    },
];

fn each_json(snapshot: &mut JsonStoreSnapshot, mut edit: impl FnMut(&mut Value)) {
    for value in snapshot
        .sessions
        .values_mut()
        .chain(snapshot.session_settings.values_mut())
        .chain(snapshot.nodes.values_mut())
        .chain(snapshot.subcalls.values_mut())
        .chain(snapshot.configs.values_mut())
        .chain(snapshot.turn_index.values_mut())
        .chain(snapshot.invocation_index.values_mut())
        .chain(snapshot.blob_meta.values_mut())
    {
        edit(value);
    }
}

fn first_step(
    snapshot: &mut JsonStoreSnapshot,
    _: &MigrationContext<'_>,
) -> std::result::Result<(), String> {
    each_json(snapshot, |value| {
        *value = json!({"stage": value["legacy"].take()})
    });
    Ok(())
}

fn last_step(
    snapshot: &mut JsonStoreSnapshot,
    ctx: &MigrationContext<'_>,
) -> std::result::Result<(), String> {
    each_json(snapshot, |value| *value = value["stage"].take());
    snapshot.blob_meta = ctx.scan_blobs_meta()?;
    migrations::migrate_v16_to_v17(snapshot, ctx)
}

fn fail_step(
    _: &mut JsonStoreSnapshot,
    _: &MigrationContext<'_>,
) -> std::result::Result<(), String> {
    Err("测试第二步转换失败".into())
}

fn invalid_step(
    snapshot: &mut JsonStoreSnapshot,
    ctx: &MigrationContext<'_>,
) -> std::result::Result<(), String> {
    last_step(snapshot, ctx)?;
    snapshot.turn_index.clear();
    Ok(())
}

fn query(layout: &StateLayout, chain: &[VersionStep]) -> StoreFormatStatus {
    query_store_format_with_registry(layout, OLD, chain).unwrap()
}

fn upgrade(
    layout: &StateLayout,
    chain: &[VersionStep],
) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    upgrade_store_with_registry(layout, OLD, chain)
}

fn backup(layout: &StateLayout, version: u32) -> PathBuf {
    layout
        .lattice_root()
        .join(format!("lattice.redb.v{version}.bak"))
}

fn assert_no_temp(layout: &StateLayout) {
    assert!(
        !layout
            .lattice_root()
            .join(format!(".lattice.redb.v{OLD}.bak.tmp"))
            .exists(),
        "不得残留本次临时副本"
    );
}

fn fixture() -> (
    tempfile::TempDir,
    StateLayout,
    upgrade_gate::StoreProjection,
) {
    let (dir, layout, db) = store();
    upgrade_gate::populate_fixture_store(&db);
    let expected = upgrade_gate::project_store(&db);
    drop(db);
    downgrade(&layout);
    (dir, layout, expected)
}

fn assert_current_data(layout: &StateLayout, expected: &upgrade_gate::StoreProjection) {
    let db = SessionStore::open(layout).expect("升级后严格打开必须通过");
    upgrade_gate::assert_projection_eq(
        &serde_json::to_value(upgrade_gate::project_store(&db)).unwrap(),
        &serde_json::to_value(expected).unwrap(),
        "合成升级",
    );
}

fn downgrade(layout: &StateLayout) {
    let db = redb::Database::open(layout.lattice_root().join("lattice.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    macro_rules! rewrite {
        ($def:expr, $key:ident, $json:expr) => {{
            let mut table = tx.open_table($def).unwrap();
            let entries: Vec<_> = table.iter().unwrap().map(|entry| {
                let (key, value) = entry.unwrap();
                (key.value().to_owned(), value.value().to_vec())
            }).collect();
            for (key, value) in entries {
                let mut bytes = OLD.to_be_bytes().to_vec();
                if $json {
                    let value: Value = serde_json::from_slice(&value[4..]).unwrap();
                    bytes.extend(canonical(&json!({"legacy": value, "obsolete": true})).unwrap());
                } else {
                    bytes.extend_from_slice(&value[4..]);
                }
                table.insert(key.$key(), bytes.as_slice()).unwrap();
            }
        }};
    }
    // 合成旧库也用 v16 的内联形状，完整保留夹具中的子调用。
    let records = load_write(&tx).unwrap();
    {
        let mut nodes = tx.open_table(NODES).unwrap();
        for ((session, node), value) in records.nodes {
            let legacy = json!({"legacy": upgrade_gate::project_node(&value), "obsolete": true});
            nodes
                .insert(
                    node_key(session, node).as_slice(),
                    old_record(OLD, &legacy).as_slice(),
                )
                .unwrap();
        }
    }
    for def in [SESSIONS, SESSION_SETTINGS, CONFIGS, TURN_INDEX, INDEX] {
        rewrite!(def, as_str, true);
    }
    tx.delete_table(SUBCALLS).unwrap();
    rewrite!(BLOBS, as_str, false);
    if OLD < 13 {
        tx.delete_table(BLOB_META).unwrap();
    } else {
        rewrite!(BLOB_META, as_str, true);
    }
    {
        let mut meta = tx.open_table(META).unwrap();
        for (key, value) in [
            ("store_kind", json!("lattice-session")),
            ("store_format_version", json!(OLD)),
        ] {
            let mut bytes = OLD.to_be_bytes().to_vec();
            bytes.extend(canonical(&value).unwrap());
            meta.insert(key, bytes.as_slice()).unwrap();
        }
    }
    tx.commit().unwrap();
}

// 失败回滚比较全部原始记录，不受 redb 打开/关闭时自身页变化影响。
type RawTable = Vec<(Vec<u8>, Vec<u8>)>;

pub(super) fn raw_records(path: &std::path::Path) -> BTreeMap<String, RawTable> {
    let db = redb::ReadOnlyDatabase::open(path).unwrap();
    let tx = db.begin_read().unwrap();
    let mut out = BTreeMap::new();
    for def in [
        META,
        SESSIONS,
        SESSION_SETTINGS,
        CONFIGS,
        TURN_INDEX,
        INDEX,
        BLOBS,
        BLOB_META,
    ] {
        if let Ok(table) = tx.open_table(def) {
            out.insert(
                redb::TableHandle::name(&def).to_owned(),
                table
                    .iter()
                    .unwrap()
                    .map(|entry| {
                        let (key, value) = entry.unwrap();
                        (key.value().as_bytes().to_vec(), value.value().to_vec())
                    })
                    .collect(),
            );
        }
    }
    for def in [NODES, SUBCALLS] {
        let Ok(table) = tx.open_table(def) else {
            continue;
        };
        out.insert(
            redb::TableHandle::name(&def).to_owned(),
            table
                .iter()
                .unwrap()
                .map(|entry| {
                    let (key, value) = entry.unwrap();
                    (key.value().to_vec(), value.value().to_vec())
                })
                .collect(),
        );
    }
    out
}

#[test]
fn unclean_shutdown_store_recovers_on_query_and_upgrades() {
    let (_dir, layout, expected) = fixture();
    let path = layout.lattice_root().join("lattice.redb");
    let before = raw_records(&path);
    // 打开后无并发写者，复制尚未执行关闭协议的持久文件，模拟进程退出时留下的状态。
    let db = redb::Database::open(&path).unwrap();
    let dirty = fs::read(&path).unwrap();
    drop(db);
    fs::write(&path, dirty).unwrap();
    assert!(
        matches!(
            redb::ReadOnlyDatabase::open(&path),
            Err(redb::DatabaseError::RepairAborted)
        ),
        "夹具必须实际触发只读打开拒绝恢复"
    );
    assert!(matches!(
        query(&layout, CHAIN),
        StoreFormatStatus::UpgradeAvailable(_)
    ));
    assert_eq!(raw_records(&path), before, "恢复不能改变已提交记录");
    assert!(matches!(
        upgrade(&layout, CHAIN).unwrap(),
        UpgradeOutcome::Upgraded(_)
    ));
    assert_current_data(&layout, &expected);
}

#[test]
fn multi_step_synthetic_upgrade_preserves_all_tables_blobs_and_cleans_older_backups() {
    let (_dir, layout, expected) = fixture();
    let path = layout.lattice_root().join("lattice.redb");
    let before = fs::read(&path).unwrap();
    let old_records = raw_records(&path);
    let old_backup = backup(&layout, OLD - 1);
    fs::write(&old_backup, b"old").unwrap();
    let distractions = [
        "lattice.redb.bak",
        "lattice.redb.v010.bak",
        "lattice.redb.v10.bak.keep",
        "other.redb.v10.bak",
    ];
    for name in distractions {
        fs::write(layout.lattice_root().join(name), b"keep").unwrap();
    }
    assert_eq!(
        query(&layout, CHAIN),
        StoreFormatStatus::UpgradeAvailable(UpgradePlan {
            from_version: OLD,
            to_version: VERSION,
            backup_path: backup(&layout, OLD),
            old_backups: vec![old_backup.clone()],
        })
    );
    assert_eq!(
        raw_records(&path),
        old_records,
        "查询时库的记录与格式版本不变"
    );
    assert_eq!(
        upgrade(&layout, CHAIN).unwrap(),
        UpgradeOutcome::Upgraded(UpgradeReport {
            from_version: OLD,
            to_version: VERSION,
            backup_path: backup(&layout, OLD),
            removed_old_backups: vec![old_backup.clone()],
            cleanup_warnings: vec![],
        })
    );
    assert_current_data(&layout, &expected);
    assert_eq!(fs::read(backup(&layout, OLD)).unwrap(), before);
    assert_eq!(raw_records(&backup(&layout, OLD)), old_records);
    for (_, bytes) in &raw_records(&path)["blobs"] {
        assert_eq!(&bytes[..4], &VERSION.to_be_bytes());
        assert!(
            expected
                .blobs
                .iter()
                .any(|blob| blob.bytes_hex == upgrade_gate::encode_bytes_hex(&bytes[4..])),
            "升级后图片原始字节必须保留"
        );
    }
    assert!(!old_backup.exists());
    for name in distractions {
        assert_eq!(fs::read(layout.lattice_root().join(name)).unwrap(), b"keep");
    }
    assert_no_temp(&layout);
    assert_eq!(
        upgrade(&layout, CHAIN).unwrap(),
        UpgradeOutcome::AlreadyCurrent { version: VERSION }
    );
}

#[test]
fn before_commit_failures_leave_store_and_backups_intact() {
    for case in 0..3 {
        let (_dir, layout, _expected) = fixture();
        let path = layout.lattice_root().join("lattice.redb");
        let old_backup = backup(&layout, OLD - 1);
        fs::write(&old_backup, b"keep").unwrap();
        let mut chain = CHAIN.to_vec();
        let (stage, failed_version) = match case {
            0 => {
                chain[1].transition = VersionTransition::Migrate(fail_step);
                (UpgradeFailureStage::Transform, VERSION)
            }
            1 => {
                chain[1].transition = VersionTransition::Migrate(invalid_step);
                (UpgradeFailureStage::Validate, VERSION)
            }
            _ => {
                let db = redb::Database::open(&path).unwrap();
                let tx = db.begin_write().unwrap();
                tx.delete_table(CONFIGS).unwrap();
                tx.commit().unwrap();
                (UpgradeFailureStage::PrepareTransaction, OLD)
            }
        };
        let before = raw_records(&path);
        let bytes = fs::read(&path).unwrap();
        assert!(
            matches!(upgrade(&layout, &chain), Err(UpgradeError::BeforeCommit { stage: actual, failed_version: version, backup_path, .. })
            if actual == stage && version == failed_version && backup_path == (case != 2).then(|| backup(&layout, OLD))),
            "失败阶段、版本与副本发布状态必须准确"
        );
        assert_eq!(
            raw_records(&path),
            before,
            "提交前失败必须保留全部原始记录和版本"
        );
        assert_eq!(fs::read(old_backup).unwrap(), b"keep");
        if case != 2 {
            assert_eq!(fs::read(backup(&layout, OLD)).unwrap(), bytes);
        } else {
            assert!(!backup(&layout, OLD).exists());
        }
        assert_no_temp(&layout);
    }
}

#[test]
fn hard_cut_on_chain_refuses_without_backup_or_record_mutation() {
    for index in 0..2 {
        let (_dir, layout, _expected) = fixture();
        let path = layout.lattice_root().join("lattice.redb");
        let before = raw_records(&path);
        let old_backup = backup(&layout, OLD - 1);
        fs::write(&old_backup, b"keep").unwrap();
        let mut chain = CHAIN.to_vec();
        chain[index].transition = VersionTransition::HardCut {
            reason: "测试不可逆结构变化",
        };
        let info = HardCutInfo {
            from_version: OLD,
            to_version: VERSION,
            cut_version: chain[index].to,
            reason: "测试不可逆结构变化",
        };
        assert_eq!(
            query(&layout, &chain),
            StoreFormatStatus::HardCut(info.clone())
        );
        assert!(
            matches!(upgrade(&layout, &chain), Err(UpgradeError::HardCut { info: actual, .. }) if actual == info)
        );
        assert_eq!(
            raw_records(&path),
            before,
            "链上有硬切时库的记录与格式版本不变"
        );
        assert_eq!(fs::read(old_backup).unwrap(), b"keep");
        assert!(!backup(&layout, OLD).exists());
        assert_no_temp(&layout);
    }
}

#[test]
fn existing_backup_file_dir_or_dangling_symlink_refuses_upgrade() {
    for case in 0..3 {
        let (_dir, layout, _expected) = fixture();
        let path = layout.lattice_root().join("lattice.redb");
        let before = raw_records(&path);
        let old_backup = backup(&layout, OLD - 1);
        fs::write(&old_backup, b"older").unwrap();
        let target = backup(&layout, OLD);
        let expected_plan = UpgradePlan {
            from_version: OLD,
            to_version: VERSION,
            backup_path: target.clone(),
            old_backups: vec![old_backup.clone()],
        };
        assert_eq!(
            query(&layout, CHAIN),
            StoreFormatStatus::UpgradeAvailable(expected_plan.clone())
        );
        let missing_target = layout.lattice_root().join("missing-target");
        match case {
            0 => fs::write(&target, b"existing-user-file").unwrap(),
            1 => {
                fs::create_dir(&target).unwrap();
                fs::write(target.join("keep.txt"), b"dir-content").unwrap();
            }
            _ => {
                std::os::unix::fs::symlink(&missing_target, &target).unwrap();
                assert!(!target.exists());
                assert!(
                    fs::symlink_metadata(&target)
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
            }
        }
        assert_eq!(
            query(&layout, CHAIN),
            StoreFormatStatus::BackupExists(expected_plan)
        );
        let Err(UpgradeError::BeforeCommit {
            stage,
            failed_version,
            backup_path,
            detail,
            source,
            ..
        }) = upgrade(&layout, CHAIN)
        else {
            panic!("同名文件存在时应在写副本前拒绝升级")
        };
        assert_eq!(stage, UpgradeFailureStage::Backup);
        assert_eq!(failed_version, OLD);
        assert!(backup_path.is_none());
        assert!(source.is_none());
        assert_eq!(detail, format!("已存在同名文件：{}", target.display()));
        assert_eq!(raw_records(&path), before);
        let kind = fs::symlink_metadata(&target).unwrap().file_type();
        match case {
            0 => {
                assert!(kind.is_file());
                assert_eq!(fs::read(&target).unwrap(), b"existing-user-file");
            }
            1 => {
                assert!(kind.is_dir());
                assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"dir-content");
            }
            _ => {
                assert!(kind.is_symlink());
                assert_eq!(fs::read_link(&target).unwrap(), missing_target);
            }
        }
        assert_eq!(fs::read(&old_backup).unwrap(), b"older");
        assert_no_temp(&layout);
    }
}

#[test]
fn backup_write_failure_and_nonfatal_old_backup_cleanup_failure() {
    for point in [
        FaultPoint::UpgradeBackupWrite,
        FaultPoint::UpgradeOldBackupRemove,
    ] {
        let (_dir, layout, expected) = fixture();
        let path = layout.lattice_root().join("lattice.redb");
        let before = fs::read(&path).unwrap();
        let old_records = raw_records(&path);
        let target = backup(&layout, OLD);
        let old_backup = backup(&layout, OLD - 1);
        fs::write(&old_backup, b"older").unwrap();
        let outcome = with_fault(point, || upgrade(&layout, CHAIN));
        if point == FaultPoint::UpgradeBackupWrite {
            assert!(matches!(
                outcome,
                Err(UpgradeError::BeforeCommit {
                    stage: UpgradeFailureStage::Backup,
                    backup_path: None,
                    ..
                })
            ));
            assert!(matches!(
                fs::symlink_metadata(&target),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            ));
            assert_eq!(
                raw_records(&path),
                old_records,
                "备份写入失败时库的记录与格式版本不变"
            );
            assert_eq!(fs::read(&old_backup).unwrap(), b"older");
            assert_no_temp(&layout);
            assert!(matches!(
                upgrade(&layout, CHAIN).unwrap(),
                UpgradeOutcome::Upgraded(_)
            ));
        } else {
            let UpgradeOutcome::Upgraded(report) = outcome.unwrap() else {
                panic!("清理失败仍应报告升级成功")
            };
            assert!(report.removed_old_backups.is_empty());
            assert_eq!(report.cleanup_warnings.len(), 1);
            assert_eq!(report.cleanup_warnings[0].path, old_backup);
            assert_eq!(fs::read(&old_backup).unwrap(), b"older");
        }
        assert_eq!(fs::read(target).unwrap(), before);
        assert_no_temp(&layout);
        assert_current_data(&layout, &expected);
    }
}

#[test]
fn commit_error_returns_uncertain_releases_db_and_preserves_all_backups() {
    for point in [
        FaultPoint::Poisoned,
        FaultPoint::UnknownBefore,
        FaultPoint::UnknownAfter,
    ] {
        let (_dir, layout, expected) = fixture();
        let path = layout.lattice_root().join("lattice.redb");
        let before = raw_records(&path);
        let bytes = fs::read(&path).unwrap();
        let old_backup = backup(&layout, OLD - 1);
        fs::write(&old_backup, b"keep").unwrap();
        let kind = if point == FaultPoint::Poisoned {
            CommitFailureKind::TransactionPoisoned
        } else {
            CommitFailureKind::OutcomeUnknown
        };
        assert!(
            matches!(with_fault(point, || upgrade(&layout, CHAIN)), Err(UpgradeError::CommitUncertain { kind: actual, backup_path, .. }) if actual == kind && backup_path == backup(&layout, OLD))
        );
        assert_eq!(fs::read(backup(&layout, OLD)).unwrap(), bytes);
        assert_eq!(fs::read(&old_backup).unwrap(), b"keep");
        if point == FaultPoint::UnknownAfter {
            assert_eq!(
                query(&layout, CHAIN),
                StoreFormatStatus::Current { version: VERSION }
            );
            assert_current_data(&layout, &expected);
        } else {
            assert_eq!(
                query(&layout, CHAIN),
                StoreFormatStatus::BackupExists(UpgradePlan {
                    from_version: OLD,
                    to_version: VERSION,
                    backup_path: backup(&layout, OLD),
                    old_backups: vec![old_backup.clone()],
                })
            );
            assert_eq!(raw_records(&path), before);
        }
    }
}

#[test]
fn v11_migration_only_adds_legacy_completed_reason() {
    let untouched = BTreeMap::from([("保留".into(), json!({"原值":[1, "正文"]}))]);
    let nodes = BTreeMap::from([
        (vec![0], json!({"kind":"root"})),
        (vec![1], json!({"kind":"input", "input":"原值"})),
        (vec![2], json!({"kind":"context_op", "op":"原值"})),
        (
            vec![3],
            json!({"kind":"step", "reply":"正文", "attempts":[
                {"progress":{"progress":"sent"}},
                {"progress":{"progress":"ended", "end":{"end":"stopped", "cause":{"cause":"deadline"}}}},
                {"progress":{"progress":"ended", "end":{"end":"completed"}, "diagnostic":null}}
            ]}),
        ),
    ]);
    let mut expected = nodes.clone();
    expected.get_mut(&vec![3]).unwrap()["attempts"][2]["progress"]["end"]["finish_reason"] =
        Value::Null;
    let mut snapshot = JsonStoreSnapshot {
        sessions: untouched.clone(),
        session_settings: untouched.clone(),
        nodes,
        subcalls: BTreeMap::new(),
        configs: untouched.clone(),
        turn_index: untouched.clone(),
        invocation_index: untouched.clone(),
        blob_meta: untouched.clone(),
    };
    let step = super::super::migrations::REGISTRY
        .iter()
        .find(|step| step.from == 11 && step.to == 12)
        .expect("必须登记 v11 到 v12 转换");
    let VersionTransition::Migrate(migrate) = step.transition else {
        panic!("必须保留旧会话");
    };
    let dir = tempfile::tempdir().unwrap();
    let db = redb::Database::create(dir.path().join("dummy.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    let ctx = super::super::upgrade::MigrationContext::for_test(&tx, 11);
    migrate(&mut snapshot, &ctx).unwrap();
    drop(tx);
    assert_eq!(snapshot.nodes, expected);
    for table in [
        snapshot.sessions,
        snapshot.session_settings,
        snapshot.configs,
        snapshot.turn_index,
        snapshot.invocation_index,
        snapshot.blob_meta,
    ] {
        assert_eq!(table, untouched);
    }
}

#[test]
fn v11_migration_reports_malformed_nodes_at_transform_stage() {
    let cases = [
        (json!(false), "nodes 记录不是 JSON 对象"),
        (json!({}), "nodes 记录的 kind 标签无效"),
        (json!({"kind":"step"}), "step 节点缺少 attempts 数组"),
        (
            json!({"kind":"step", "attempts":false}),
            "step 节点缺少 attempts 数组",
        ),
        (
            json!({"kind":"step", "attempts":[false]}),
            "step 尝试不是 JSON 对象",
        ),
        (
            json!({"kind":"step", "attempts":[{}]}),
            "step 尝试缺少 progress 对象",
        ),
        (
            json!({"kind":"step", "attempts":[{"progress":{}}]}),
            "step 尝试的 progress 标签无效",
        ),
        (
            json!({"kind":"step", "attempts":[{"progress":{"progress":"ended"}}]}),
            "ended 尝试缺少 end 对象",
        ),
        (
            json!({"kind":"step", "attempts":[{"progress":{"progress":"ended", "end":{}}}]}),
            "ended 尝试的 end 标签无效",
        ),
        (
            json!({"kind":"step", "attempts":[{"progress":{"progress":"ended", "end":{"end":"completed", "finish_reason":null}}}]}),
            "v11 completed 尝试包含未知字段",
        ),
    ];
    for (wire, expected_detail) in cases {
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        fs::create_dir_all(layout.lattice_root()).unwrap();
        let path = layout.lattice_root().join("lattice.redb");
        fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store-format/v11.redb"),
            &path,
        )
        .unwrap();
        {
            let db = redb::Database::open(&path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut table = tx.open_table(NODES).unwrap();
                let mut bytes = 11_u32.to_be_bytes().to_vec();
                bytes.extend(canonical(&wire).unwrap());
                table
                    .insert(node_key(sid(1), NodeId(2)).as_slice(), bytes.as_slice())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        let before = raw_records(&path);
        let Err(UpgradeError::BeforeCommit {
            stage,
            failed_version,
            detail,
            ..
        }) = upgrade_store(&layout)
        else {
            panic!("损坏的旧节点必须在转换阶段拒绝");
        };
        assert_eq!(stage, UpgradeFailureStage::Transform);
        assert_eq!(failed_version, 12);
        assert_eq!(detail, expected_detail);
        assert_eq!(raw_records(&path), before, "转换失败保持旧记录原样");
    }
}

#[test]
fn production_upgrade_builds_blob_meta_and_rejects_corrupt_old_blob() {
    let fixtures_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store-format");

    // 1. 真实 v11 与 v12 夹具经生产 REGISTRY 升至当前版本，
    //    生成匹配的 blob_meta 且所有图片读时核验通过。
    for from_version in [11_u32, 12_u32] {
        let fixture = fixtures_dir.join(format!("v{from_version}.redb"));
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        fs::create_dir_all(layout.lattice_root()).unwrap();
        let path = layout.lattice_root().join("lattice.redb");
        fs::copy(&fixture, &path).unwrap();

        assert_eq!(
            query_store_format(&layout).unwrap(),
            StoreFormatStatus::UpgradeAvailable(UpgradePlan {
                from_version,
                to_version: VERSION,
                backup_path: backup(&layout, from_version),
                old_backups: vec![],
            })
        );
        let UpgradeOutcome::Upgraded(report) = upgrade_store(&layout).unwrap() else {
            panic!("v{from_version} 夹具应经生产转换链成功升至当前版本");
        };
        assert_eq!(
            (report.from_version, report.to_version),
            (from_version, VERSION)
        );
        let upgraded_raw = raw_records(&path);
        assert_eq!(
            upgraded_raw["blob_meta"].len(),
            upgraded_raw["blobs"].len(),
            "v{from_version} 升级后 blob_meta 条目数必须与 blobs 一致"
        );
        let db = SessionStore::open(&layout).expect("升级后的会话库必须通过严格打开");
        let projection = upgrade_gate::project_store(&db);
        assert_eq!(projection.blobs.len(), 2);
    }

    // 2. v11 / v12 库中的 blobs 载荷被篡改时，升级在 12 -> 13 Transform 阶段失败，事务回滚且原库记录不变。
    for from_version in [11_u32, 12_u32] {
        let fixture = fixtures_dir.join(format!("v{from_version}.redb"));
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        fs::create_dir_all(layout.lattice_root()).unwrap();
        let path = layout.lattice_root().join("lattice.redb");
        fs::copy(&fixture, &path).unwrap();
        {
            let db = redb::Database::open(&path).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut blobs = tx.open_table(BLOBS).unwrap();
                let (key, mut bytes) = {
                    let (k, v) = blobs.first().unwrap().unwrap();
                    (k.value().to_owned(), v.value().to_vec())
                };
                *bytes.last_mut().unwrap() ^= 0xFF;
                blobs.insert(key.as_str(), bytes.as_slice()).unwrap();
            }
            tx.commit().unwrap();
        }
        let before = raw_records(&path);
        let err =
            upgrade_store(&layout).expect_err("损坏的旧版 blobs 在 12 -> 13 升级转换时必须被拒绝");
        assert!(
            matches!(
                err,
                UpgradeError::BeforeCommit {
                    from_version: actual_from,
                    to_version: VERSION,
                    failed_version: 13,
                    stage: UpgradeFailureStage::Transform,
                    backup_path: Some(_),
                    ..
                } if actual_from == from_version
            ),
            "预期在 Transform(13) 阶段拒绝损坏的 v{from_version} 图片，实际为：{err:?}"
        );
        assert_eq!(
            raw_records(&path),
            before,
            "v{from_version} -> v{VERSION} 升级失败后原库记录不得改变"
        );
    }
}

fn old_step(tx: &redb::WriteTransaction, node: u64) -> Value {
    let nodes = tx.open_table(NODES).unwrap();
    let key = node_key(sid(1), NodeId(node));
    let bytes = nodes.get(key.as_slice()).unwrap().unwrap();
    serde_json::from_slice(&bytes.value()[4..]).unwrap()
}

fn old_record(version: u32, value: &Value) -> Vec<u8> {
    let mut bytes = version.to_be_bytes().to_vec();
    bytes.extend(canonical(value).unwrap());
    bytes
}

fn upgrade_second_turn(
    version: u32,
    edit: impl FnOnce(&mut Value, &redb::WriteTransaction),
) -> (tempfile::TempDir, SessionStore) {
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    fs::create_dir_all(layout.lattice_root()).unwrap();
    let path = layout.lattice_root().join("lattice.redb");
    fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/store-format/v{version}.redb")),
        &path,
    )
    .unwrap();
    {
        let db = redb::Database::open(&path).unwrap();
        let tx = db.begin_write().unwrap();
        let mut node = old_step(&tx, 6);
        edit(&mut node, &tx);
        tx.open_table(NODES)
            .unwrap()
            .insert(
                node_key(sid(1), NodeId(6)).as_slice(),
                old_record(version, &node).as_slice(),
            )
            .unwrap();
        tx.commit().unwrap();
    }
    assert!(
        matches!(upgrade_store(&layout).unwrap(), UpgradeOutcome::Upgraded(report) if report.from_version == version && report.to_version == VERSION)
    );
    (dir, SessionStore::open(&layout).unwrap())
}

#[test]
fn stopped_attempts_survive_real_v11_through_v14_upgrades() {
    for version in [11_u32, 12, 13, 14] {
        let (_dir, db) = upgrade_second_turn(version, |node, _| {
            node["reply"] = Value::Null;
            node["progress"] =
                json!({"progress":"closed", "end":{"end":"stop", "cause":{"cause":"cancelled"}}});
            node["attempts"][0]["progress"]["end"] =
                json!({"end":"stopped", "cause":{"cause":"cancelled"}});
        });
        let turn = db
            .begin_read()
            .unwrap()
            .turn_detail(sid(1), tid(2))
            .unwrap();
        assert_eq!(turn.summary.outcome, PublicTurnOutcome::Cancelled);
        assert_eq!(
            turn.steps[0].attempts[0].end,
            AttemptEndDetail::Stopped {
                cause: StopCause::Cancelled,
                diagnostic: None,
                partial_text: None
            }
        );
    }
}

#[test]
fn slots_survive_real_v11_through_v15_upgrades() {
    let terminal = |payload: Value| {
        json!({
            "progress": "terminal",
            "result": {"invocation_id": iid(2), "name": "observe__workspace", "payload": payload}
        })
    };
    for version in 11..=15 {
        for (progress, stop, outcome, reason, cause, turn_outcome) in [
            (
                terminal(json!({"outcome":"indeterminate","payload":"cancelled"})),
                json!({"cause":"cancelled"}),
                ToolResultOutcome::Cancelled,
                None,
                StopCause::Cancelled,
                PublicTurnOutcome::Cancelled,
            ),
            (
                terminal(json!({"outcome":"indeterminate","payload":"reported"})),
                json!({"cause":"invocation_indeterminate","invocation_id":iid(2)}),
                ToolResultOutcome::Indeterminate,
                Some(SlotReason::Indeterminate(IndeterminateCause::Reported)),
                StopCause::InvocationIndeterminate {
                    invocation_id: iid(2),
                },
                PublicTurnOutcome::Failed,
            ),
            (
                terminal(json!({"outcome":"succeeded","payload":{
                    "kind":"json","value":{"secret-result":42},"byte_length":20,
                    "digest":"dc7f0022752917a6ec08325e12f07e01547f7dd59b47a451f0873efbf69ae521"
                }})),
                json!({"cause":"process_exit"}),
                ToolResultOutcome::Succeeded,
                None,
                StopCause::ProcessExit,
                PublicTurnOutcome::Failed,
            ),
            (
                terminal(json!({"outcome":"failed","payload":{"code":"io","message":"读取失败"}})),
                json!({"cause":"process_exit"}),
                ToolResultOutcome::Failed,
                Some(SlotReason::Failed { code: "io".into() }),
                StopCause::ProcessExit,
                PublicTurnOutcome::Failed,
            ),
            (
                json!({"progress":"started"}),
                json!({"cause":"process_exit"}),
                ToolResultOutcome::Indeterminate,
                Some(SlotReason::Indeterminate(IndeterminateCause::NoResult)),
                StopCause::ProcessExit,
                PublicTurnOutcome::Failed,
            ),
            (
                json!({"progress":"registered"}),
                json!({"cause":"process_exit"}),
                ToolResultOutcome::NotExecuted,
                None,
                StopCause::ProcessExit,
                PublicTurnOutcome::Failed,
            ),
        ] {
            // 只有旧取消载荷需要改写，逐版验证它。其余形状在 v15 验证原样保留。
            if version < 15 && outcome != ToolResultOutcome::Cancelled {
                continue;
            }
            let (_dir, db) = upgrade_second_turn(version, |node, tx| {
                // 沿用旧库首轮的工具调用及绑定，在第二轮分配独立的调用标识和索引。
                let mut first = old_step(tx, 2);
                node["attempts"] = first["attempts"].take();
                node["reply"] = first["reply"].take();
                let call = &mut node["reply"]["parts"][1]["semantic"]["tool_call"]["call"];
                call["invocation_id"] = json!(iid(2));
                call["address"]["message"]["turn_id"] = json!(tid(2));
                let index = json!({"address":call["address"]});
                tx.open_table(INDEX)
                    .unwrap()
                    .insert(
                        iid(2).to_string().as_str(),
                        old_record(version, &index).as_slice(),
                    )
                    .unwrap();
                let mut binding = first["slots"][0]["binding"].take();
                binding["invocation_id"] = json!(iid(2));
                binding["identity"]["turn_id"] = json!(tid(2));
                node["slots"] = json!([{"binding":binding,"progress":progress}]);
                node["progress"] = json!({"progress":"closed","end":{"end":"stop","cause":stop}});
            });
            let read = db.begin_read().unwrap();
            let turn = read.turn_detail(sid(1), tid(2)).unwrap();
            let step = &turn.steps[0];
            assert_eq!(step.end, StepEnd::Stop { cause });
            assert_eq!(turn.summary.outcome, turn_outcome);
            let [slot] = step.slots.as_slice() else {
                panic!("第二轮应有一个调用槽位")
            };
            assert_eq!(slot.outcome, outcome);
            assert_eq!(slot.reason, reason);
            let first = read.turn_detail(sid(1), tid(1)).unwrap();
            for step in first.steps.iter().chain(&turn.steps) {
                assert!(step.slots.iter().all(|slot| slot.subcalls.is_empty()));
            }
            for session in [sid(1), sid(2)] {
                assert!(
                    read.session_settings(session)
                        .unwrap()
                        .node_names
                        .is_empty()
                );
            }
        }
    }
}
