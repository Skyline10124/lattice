// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_local::{LocalClient, new_session_id};
use lattice_session::store::{SessionStore, rewrite_test_store_meta_version};
use std::os::unix::fs::PermissionsExt;

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("升级测试等待超时")
}

async fn start(
    layout: StateLayout,
    timeout: Duration,
) -> (
    Arc<Backend>,
    LocalClient,
    tokio::task::JoinHandle<ServeExit>,
) {
    let (ready, receiver) = oneshot::channel();
    let server_layout = layout.clone();
    let (_stop, stop) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(async move {
        serve_with_backend(server_layout.clone(), timeout, stop, move || {
            let mut backend = Backend::with_tls_roots(
                server_layout.clone(),
                Some(server_layout.lattice_root().parent().unwrap().to_path_buf()),
                "升级测试".into(),
                vec![],
                Arc::new(crate::turn::NoTools),
            );
            Arc::get_mut(&mut backend).unwrap().metadata =
                super::super::metadata::MetadataRefresh::without_network();
            ready.send(backend.clone()).ok().unwrap();
            backend
        })
        .await
        .unwrap()
    });
    let backend = bounded(receiver).await.unwrap();
    (backend, LocalClient::new(layout), task)
}

async fn finish(
    backend: Arc<Backend>,
    client: LocalClient,
    task: tokio::task::JoinHandle<ServeExit>,
) {
    let stopping = tokio::spawn(async move { client.request_stop().await.unwrap().0 });
    let status = bounded(stopping).await.unwrap();
    assert_eq!(status.unconfirmed_operations, 0);
    drop(backend);
    let exit = bounded(task).await.unwrap();
    assert_eq!(exit.drain, DrainOutcome::Completed);
    assert!(exit.failure.is_none());
    drop(exit.instance);
}

#[tokio::test]
async fn store_upgrade_real_ipc_absent_current_old_newer_and_legacy() {
    let current = crate::current_store_format_version();
    let newer = current + 1;
    let fixtures_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lattice-session/tests/fixtures/store-format");
    for version in [
        None,
        Some(current),
        Some(15),
        Some(14),
        Some(13),
        Some(12),
        Some(11),
        Some(10),
        Some(newer),
        Some(0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        if let Some(version) = version {
            if version == 0 {
                std::fs::create_dir_all(layout.lattice_root().join("sessions.git")).unwrap();
            } else if matches!(version, 11..=15) && current > version {
                std::fs::create_dir_all(layout.lattice_root()).unwrap();
                std::fs::copy(
                    fixtures_dir.join(format!("v{version}.redb")),
                    layout.lattice_root().join("lattice.redb"),
                )
                .unwrap();
            } else {
                drop(SessionStore::create(&layout).unwrap());
                if version != current {
                    rewrite_test_store_meta_version(&layout, version).unwrap();
                }
            }
            std::fs::set_permissions(
                layout.lattice_root(),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        let (backend, client, task) = start(layout.clone(), Duration::from_secs(5)).await;
        if version.is_none() {
            assert_no_store_files(&layout);
        }
        let status = bounded(client.store_format()).await;
        let upgrade = bounded(client.upgrade_store()).await;
        match version {
            None => {
                assert_eq!(status.unwrap(), StoreFormatStatus::NotInitialized);
                let error = upgrade.unwrap_err();
                assert_eq!(error.kind, LocalErrorKind::StoreUnavailable);
                assert!(matches!(
                    error.store.as_deref(),
                    Some(StoreDiagnostic::NotInitialized { .. })
                ));
                assert_no_store_files(&layout);
            }
            Some(v) if v == current => {
                assert_eq!(
                    status.unwrap(),
                    StoreFormatStatus::Current { version: current }
                );
                assert_eq!(
                    upgrade.unwrap(),
                    StoreUpgradeResult::AlreadyCurrent { version: current }
                );
                super::super::tests::configure(dir.path(), "http://127.0.0.1:1/v1");
                client.configure(configure_new(dir.path())).await.unwrap();
                assert_eq!(
                    client.store_format().await.unwrap(),
                    StoreFormatStatus::Current { version: current }
                );
                assert_eq!(
                    client.upgrade_store().await.unwrap(),
                    StoreUpgradeResult::AlreadyCurrent { version: current }
                );
            }
            Some(from_version @ 11..=15) => {
                let backup = layout
                    .lattice_root()
                    .join(format!("lattice.redb.v{from_version}.bak"));
                assert_eq!(
                    status.unwrap(),
                    StoreFormatStatus::UpgradeAvailable {
                        plan: lattice_ipc::StoreUpgradePlan {
                            from_version,
                            to_version: current,
                            backup_path: backup.clone(),
                            old_backups: vec![],
                        }
                    }
                );
                assert_eq!(
                    upgrade.unwrap(),
                    StoreUpgradeResult::Upgraded {
                        report: lattice_ipc::StoreUpgradeReport {
                            from_version,
                            to_version: current,
                            backup_path: backup.clone(),
                            removed_old_backups: vec![],
                            cleanup_warnings: vec![],
                        }
                    }
                );
                assert!(backup.is_file());
                assert_eq!(
                    bounded(client.store_format()).await.unwrap(),
                    StoreFormatStatus::Current { version: current }
                );
                assert_eq!(bounded(client.list_sessions()).await.unwrap().len(), 2);
                let turn =
                    lattice_local::TurnId::parse("00000000-0000-4000-8000-000000000001").unwrap();
                let lattice_ipc::TurnLookup::Accepted { turn: detail } =
                    bounded(client.turn(turn)).await.unwrap()
                else {
                    panic!("升级后必须保留轮次");
                };
                if from_version == 11 {
                    assert!(matches!(
                        &detail.steps[1].attempts[0].end,
                        lattice_local::AttemptEndDetail::Completed {
                            finish_reason: None,
                            ..
                        }
                    ));
                } else {
                    assert!(matches!(
                        &detail.steps[1].attempts[0].end,
                        lattice_local::AttemptEndDetail::Completed {
                            finish_reason: Some(_),
                            ..
                        }
                    ));
                }
            }
            Some(0) => {
                for error in [status.unwrap_err(), upgrade.unwrap_err()] {
                    assert_eq!(error.kind, LocalErrorKind::StoreUnavailable);
                    assert!(matches!(
                        error.store.as_deref(),
                        Some(StoreDiagnostic::LegacyStores { .. })
                    ));
                }
            }
            Some(version) => {
                let info = lattice_ipc::StoreNoMigrationPathInfo {
                    found_version: version,
                    supported_version: current,
                    reason: if version < 11 {
                        lattice_ipc::StoreNoMigrationReason::BelowRetentionFloor { min_version: 11 }
                    } else {
                        lattice_ipc::StoreNoMigrationReason::NewerThanSupported
                    },
                };
                assert_eq!(status.unwrap(), StoreFormatStatus::NoMigrationPath { info });
                assert_eq!(
                    upgrade.unwrap(),
                    StoreUpgradeResult::NoMigrationPath { info }
                );
            }
        }
        finish(backend, client, task).await;
    }
}

fn assert_no_store_files(layout: &StateLayout) {
    for entry in std::fs::read_dir(layout.lattice_root()).unwrap() {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        assert!(
            name != "lattice.redb"
                && !(name.starts_with("lattice.redb.v") && name.ends_with(".bak"))
                && !(name.starts_with(".lattice.redb.v") && name.ends_with(".bak.tmp")),
            "未初始化操作不应写会话库或副本：{name}"
        );
    }
}

fn configure_new(workspace: &std::path::Path) -> ConfigureRequest {
    ConfigureRequest {
        session: ConfigureSession::New(new_session_id()),
        workspace: workspace.into(),
        agent: Some(lattice_session::AgentName::parse("local-test").unwrap()),
        model: None,
        effort: None,
        node_names: None,
    }
}

#[derive(Clone, Copy)]
enum UpgradeBehavior {
    Upgraded,
    CommitUncertain,
    Panic,
}

struct UpgradeGate {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    behavior: UpgradeBehavior,
}

impl crate::stores::StoreUpgradeOps for UpgradeGate {
    fn upgrade(&self, layout: &StateLayout) -> crate::stores::UpgradeResult {
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("升级屏障未放行");
        let current = crate::current_store_format_version();
        match self.behavior {
            UpgradeBehavior::Upgraded => {
                rewrite_test_store_meta_version(layout, current).unwrap();
                crate::stores::UpgradeResult::Upgraded(lattice_session::store::UpgradeReport {
                    from_version: 10,
                    to_version: current,
                    backup_path: layout.lattice_root().join("lattice.redb.v10.bak"),
                    removed_old_backups: vec![layout.lattice_root().join("lattice.redb.v9.bak")],
                    cleanup_warnings: vec![],
                })
            }
            UpgradeBehavior::CommitUncertain => crate::stores::UpgradeResult::CommitUncertain {
                from_version: 10,
                to_version: current,
                backup_path: layout.lattice_root().join("lattice.redb.v10.bak"),
            },
            UpgradeBehavior::Panic => panic!("模拟升级线程 panic"),
        }
    }
}

fn arm_upgrade(
    backend: &Backend,
    behavior: UpgradeBehavior,
) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered, receiver) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *backend.stores.upgrade_ops.lock().unwrap() = Some(Arc::new(UpgradeGate {
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(wait),
        behavior,
    }));
    (receiver, release)
}

fn upgrade_report(layout: &StateLayout) -> StoreUpgradeResult {
    StoreUpgradeResult::Upgraded {
        report: lattice_ipc::StoreUpgradeReport {
            from_version: 10,
            to_version: crate::current_store_format_version(),
            backup_path: layout.lattice_root().join("lattice.redb.v10.bak"),
            removed_old_backups: vec![layout.lattice_root().join("lattice.redb.v9.bak")],
            cleanup_warnings: vec![],
        },
    }
}

#[tokio::test]
async fn store_upgrade_blocks_store_requests_but_wakes_query_and_preserves_session() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    let sid = crate::stores::upgrade_tests::create_test_session(&layout, false);
    rewrite_test_store_meta_version(&layout, 10).unwrap();
    std::fs::set_permissions(
        layout.lattice_root(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let (backend, client, task) = start(layout.clone(), Duration::from_secs(5)).await;
    assert!(matches!(
        client.list_sessions().await.unwrap_err().store.as_deref(),
        Some(StoreDiagnostic::UnsupportedVersion { found: 10, .. })
    ));
    let (entered, release) = arm_upgrade(&backend, UpgradeBehavior::Upgraded);
    let upgrading = tokio::spawn({
        let client = client.clone();
        async move { client.upgrade_store().await }
    });
    bounded(entered).await.unwrap();
    for error in [
        bounded(client.list_sessions()).await.unwrap_err(),
        bounded(client.configure(configure_new(dir.path())))
            .await
            .unwrap_err(),
        bounded(backend.service().head(sid)).await.unwrap_err(),
        bounded(client.upgrade_store()).await.unwrap_err(),
    ] {
        assert_eq!(error.kind, LocalErrorKind::StoreUnavailable);
        assert!(error.recovery.is_none());
    }
    let status = bounded(client.status()).await.unwrap();
    assert_eq!(status.unconfirmed_operations, 0);
    assert_eq!(status.owners, 0);
    let query = client.store_format();
    tokio::pin!(query);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut query)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    assert_eq!(
        bounded(upgrading).await.unwrap().unwrap(),
        upgrade_report(&layout)
    );
    assert_eq!(
        bounded(query).await.unwrap(),
        StoreFormatStatus::Current {
            version: crate::current_store_format_version(),
        }
    );
    let sessions = bounded(client.list_sessions()).await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session.session_id, sid);
    finish(backend, client.clone(), task).await;
}

#[tokio::test]
async fn store_upgrade_stop_drains_or_times_out_and_rejects_new_upgrade() {
    for (timed_out, behavior) in [
        (false, UpgradeBehavior::Upgraded),
        (true, UpgradeBehavior::Upgraded),
        (true, UpgradeBehavior::CommitUncertain),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        drop(SessionStore::create(&layout).unwrap());
        rewrite_test_store_meta_version(&layout, 10).unwrap();
        std::fs::set_permissions(
            layout.lattice_root(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let (backend, client, task) = start(layout.clone(), Duration::from_secs(5)).await;
        let (entered, release) = arm_upgrade(&backend, behavior);
        let upgrading = tokio::spawn({
            let client = client.clone();
            async move { client.upgrade_store().await }
        });
        bounded(entered).await.unwrap();
        let query = client.store_format();
        tokio::pin!(query);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut query)
                .await
                .is_err()
        );
        let (tail_entered, tail_release) = tests::arm(&backend.gates.listener_close);
        let mut stopping = backend.service().stopping();
        let stop_task = tokio::spawn({
            let client = client.clone();
            async move { client.request_stop().await.unwrap().0 }
        });
        bounded(stopping.wait()).await;
        assert_eq!(
            bounded(client.upgrade_store()).await.unwrap_err().kind,
            LocalErrorKind::Stopping
        );
        if timed_out {
            // 确认 Draining 仍拒绝新请求后，再精确推进到排空期限。
            if let StopPhase::Draining { deadline } = &mut lock(&backend.admission).stop {
                *deadline = tokio::time::Instant::now();
            }
            backend.changed.send_modify(|v| *v += 1);
            assert!(bounded(&mut query).await.is_err());
            let status = bounded(stop_task).await.unwrap();
            assert_eq!(status.unconfirmed_operations, 1);
            release.send(()).unwrap();
        } else {
            assert!(!stop_task.is_finished(), "升级未结束不能完成排空");
            release.send(()).unwrap();
            assert_eq!(
                bounded(&mut query).await.unwrap(),
                StoreFormatStatus::Current {
                    version: crate::current_store_format_version(),
                }
            );
            let status = bounded(stop_task).await.unwrap();
            assert_eq!(status.unconfirmed_operations, 0);
        }
        let result = bounded(upgrading).await.unwrap().unwrap();
        if matches!(behavior, UpgradeBehavior::CommitUncertain) {
            assert_eq!(
                result,
                StoreUpgradeResult::CommitOutcomeUnknown {
                    from_version: 10,
                    to_version: crate::current_store_format_version(),
                    backup_path: layout.lattice_root().join("lattice.redb.v10.bak"),
                    reason: "后台已停写，无法重开会话库核对提交结果".into(),
                    store: None,
                }
            );
            assert_eq!(
                backend.status().unconfirmed_operations,
                1,
                "排空超时已计入的升级不能因结果未知而重复计数"
            );
        } else {
            assert_eq!(result, upgrade_report(&layout));
        }
        bounded(tail_entered).await.unwrap();
        tail_release.send(()).unwrap();
        drop(backend);
        let exit = bounded(task).await.unwrap();
        assert_eq!(
            exit.drain,
            if timed_out {
                DrainOutcome::TimedOut
            } else {
                DrainOutcome::Completed
            }
        );
        assert!(exit.failure.is_none());
        drop(exit.instance);
    }
}

#[tokio::test]
async fn store_upgrade_unknown_outcome_or_worker_panic_counts_unconfirmed() {
    let mut counts = Vec::new();
    for (label, corrupt, behavior) in [
        ("核对确认已升级", false, UpgradeBehavior::CommitUncertain),
        ("结果未知", true, UpgradeBehavior::CommitUncertain),
        ("升级线程 panic", false, UpgradeBehavior::Panic),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        crate::stores::upgrade_tests::create_test_session(&layout, corrupt);
        if matches!(behavior, UpgradeBehavior::Panic) {
            rewrite_test_store_meta_version(&layout, 10).unwrap();
        }
        std::fs::set_permissions(
            layout.lattice_root(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let (backend, client, task) = start(layout.clone(), Duration::from_secs(5)).await;
        let (entered, release) = arm_upgrade(&backend, behavior);
        let upgrading = tokio::spawn({
            let client = client.clone();
            async move { client.upgrade_store().await }
        });
        bounded(entered).await.unwrap();
        release.send(()).unwrap();
        let result = bounded(upgrading).await.unwrap();
        let current = crate::current_store_format_version();
        match behavior {
            UpgradeBehavior::CommitUncertain if corrupt => {
                assert!(matches!(
                    result.unwrap(),
                    StoreUpgradeResult::CommitOutcomeUnknown {
                        from_version: 10,
                        to_version,
                        backup_path,
                        ..
                    } if to_version == current
                        && backup_path == layout.lattice_root().join("lattice.redb.v10.bak")
                ));
            }
            UpgradeBehavior::CommitUncertain => {
                assert_eq!(
                    result.unwrap(),
                    StoreUpgradeResult::CommitVerifiedUpgraded {
                        from_version: 10,
                        to_version: current,
                        backup_path: layout.lattice_root().join("lattice.redb.v10.bak"),
                    }
                );
            }
            UpgradeBehavior::Panic => {
                assert_eq!(
                    result.unwrap_err().recovery.unwrap().cause,
                    RecoveryCause::WorkerFailed
                );
            }
            UpgradeBehavior::Upgraded => unreachable!("本场景仅模拟提交结果不确定或线程 panic"),
        }
        let status = bounded(client.request_stop()).await.unwrap().0;
        counts.push((label, status.unconfirmed_operations));
        drop(backend);
        let exit = bounded(task).await.unwrap();
        assert_eq!(exit.drain, DrainOutcome::Completed);
        assert!(exit.failure.is_none());
        drop(exit.instance);
    }
    assert_eq!(
        counts,
        [
            ("核对确认已升级", 0),
            ("结果未知", 1),
            ("升级线程 panic", 1)
        ],
        "升级结果未知和线程 panic 应各计入一次未确认操作"
    );
}

#[tokio::test]
async fn store_format_remains_available_during_drain_without_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let layout = StateLayout::in_state_root(dir.path());
    let (backend, client, task) = start(layout, Duration::from_secs(5)).await;
    let cleanup = backend.begin_cleanup().unwrap();
    backend.begin_stop();
    assert_eq!(
        bounded(client.store_format()).await.unwrap(),
        StoreFormatStatus::NotInitialized
    );
    assert_eq!(
        bounded(client.upgrade_store()).await.unwrap_err().kind,
        LocalErrorKind::Stopping
    );
    drop(cleanup);
    drop(backend);
    let exit = bounded(task).await.unwrap();
    assert_eq!(exit.drain, DrainOutcome::Completed);
    assert!(exit.failure.is_none());
    drop(exit.instance);
}
