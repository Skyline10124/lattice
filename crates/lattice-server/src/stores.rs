// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Backend 的当前库代管理；租约随真正的阻塞/执行 worker 存活。
use crate::session::{ApiError, Result, SessionApi};
use lattice_session::{
    StateLayout,
    store::{SessionStore, StoreError},
};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{OwnedRwLockReadGuard, RwLock, watch};

#[derive(Clone, Copy)]
enum RecoveryReason {
    Commit,
    CreationDurabilityUnknown,
}

enum StoreState {
    Unopened,
    Upgrading,
    Ready {
        generation: u64,
        store: Arc<SessionStore>,
        shutdown: Arc<AtomicBool>,
    },
    Quiescing {
        generation: u64,
        reason: RecoveryReason,
        old: Option<Arc<SessionStore>>,
    },
    Unavailable(ApiError),
    /// 停机排空超时后的终态；停写的库句柄留在这里，随 `StoreManager` 最终释放时关闭会话库。
    Stopped {
        _store: Option<Arc<SessionStore>>,
    },
}

pub(crate) struct StoreLease {
    pub(crate) generation: u64,
    pub(crate) manager: Weak<StoreManager>,
    pub(crate) shutdown: Arc<AtomicBool>,
    _read: OwnedRwLockReadGuard<()>,
}

pub(crate) struct StoreManager {
    layout: StateLayout,
    state: Mutex<StoreState>,
    leases: Arc<RwLock<()>>,
    opening: Arc<tokio::sync::Mutex<()>>,
    changed: watch::Sender<u64>,
    #[cfg(test)]
    pub(crate) creation_sync_probe: Mutex<Option<CreationSyncProbe>>,
    #[cfg(test)]
    pub(crate) upgrade_ops: Mutex<Option<Arc<dyn StoreUpgradeOps>>>,
}

pub(crate) enum UpgradeResult {
    AlreadyCurrent {
        version: u32,
    },
    Upgraded(lattice_session::store::UpgradeReport),
    HardCut(lattice_session::store::HardCutInfo),
    NoMigrationPath(lattice_session::store::NoMigrationPathInfo),
    BeforeCommit {
        from_version: u32,
        to_version: u32,
        failed_version: u32,
        stage: lattice_session::store::UpgradeFailureStage,
        backup_path: Option<std::path::PathBuf>,
        detail: String,
        source: Option<Box<StoreError>>,
    },
    CommitUncertain {
        from_version: u32,
        to_version: u32,
        backup_path: std::path::PathBuf,
    },
    Store(StoreError),
}

impl
    From<
        std::result::Result<
            lattice_session::store::UpgradeOutcome,
            lattice_session::store::UpgradeError,
        >,
    > for UpgradeResult
{
    fn from(
        value: std::result::Result<
            lattice_session::store::UpgradeOutcome,
            lattice_session::store::UpgradeError,
        >,
    ) -> Self {
        use lattice_session::store::{UpgradeError as E, UpgradeOutcome as O};
        match value {
            Ok(O::AlreadyCurrent { version }) => Self::AlreadyCurrent { version },
            Ok(O::Upgraded(report)) => Self::Upgraded(report),
            Err(E::HardCut { path: _, info }) => Self::HardCut(info),
            Err(E::NoMigrationPath { path: _, info }) => Self::NoMigrationPath(info),
            Err(E::BeforeCommit {
                path: _,
                from_version,
                to_version,
                failed_version,
                stage,
                backup_path,
                detail,
                source,
            }) => Self::BeforeCommit {
                from_version,
                to_version,
                failed_version,
                stage,
                backup_path,
                detail,
                source,
            },
            Err(E::CommitUncertain {
                path: _,
                from_version,
                to_version,
                backup_path,
                kind: _,
                source: _,
            }) => Self::CommitUncertain {
                from_version,
                to_version,
                backup_path,
            },
            Err(E::Store(error)) => Self::Store(error),
        }
    }
}

/// 后台登记的在途升级；随升级 worker 结束释放。
pub(crate) trait UpgradeRegistration: Send + 'static {
    /// 升级结果为 `CommitOutcomeUnknown` 时调用，早于释放登记。
    fn outcome_unknown(&mut self);
}

#[cfg(test)]
impl UpgradeRegistration for () {
    fn outcome_unknown(&mut self) {}
}

#[cfg(test)]
pub(crate) trait StoreUpgradeOps: Send + Sync {
    fn query(
        &self,
        layout: &StateLayout,
    ) -> lattice_session::store::Result<lattice_session::store::StoreFormatStatus> {
        lattice_session::store::query_store_format(layout)
    }
    fn upgrade(&self, layout: &StateLayout) -> UpgradeResult;
}

struct UpgradeLease {
    manager: Arc<StoreManager>,
    write: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

impl UpgradeLease {
    fn finish(&mut self, next: StoreState) -> bool {
        let published = {
            let mut state = self.manager.state.lock().expect("会话库状态锁已损坏");
            let published = matches!(*state, StoreState::Upgrading);
            if published {
                *state = next;
            }
            drop(self.write.take());
            published
        };
        self.manager.notify();
        published
    }
}

impl Drop for UpgradeLease {
    fn drop(&mut self) {
        if self.write.is_some() {
            // panic 的状态收尾只归此租约；连接任务只转交 WorkerFailed。
            self.finish(StoreState::Unavailable(ApiError::WorkerFailed));
        }
    }
}

impl StoreManager {
    pub(crate) fn new(layout: StateLayout) -> Arc<Self> {
        Arc::new(Self {
            layout,
            state: Mutex::new(StoreState::Unopened),
            leases: Arc::default(),
            opening: Arc::default(),
            changed: watch::channel(0).0,
            #[cfg(test)]
            creation_sync_probe: Mutex::default(),
            #[cfg(test)]
            upgrade_ops: Mutex::default(),
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(crate) fn is_stopped(&self) -> bool {
        matches!(
            *self.state.lock().expect("store manager poisoned"),
            StoreState::Stopped { .. }
        )
    }

    #[cfg(test)]
    pub(crate) fn ready_generation(&self) -> Option<u64> {
        match &*self.state.lock().unwrap() {
            StoreState::Ready { generation, .. } => Some(*generation),
            _ => None,
        }
    }

    fn open_store(&self, create: bool) -> lattice_session::store::Result<SessionStore> {
        let open = || {
            if create {
                SessionStore::create(&self.layout)
            } else {
                SessionStore::open(&self.layout)
            }
        };
        #[cfg(test)]
        if let Some(probe) = self.creation_sync_probe.lock().unwrap().clone() {
            return lattice_session::store::with_test_creation_sync_probe(move || probe(), open);
        }
        open()
    }

    fn notify(&self) {
        self.changed.send_modify(|version| *version += 1);
    }

    pub(crate) async fn acquire(self: &Arc<Self>, create: bool) -> Result<SessionApi> {
        let read = {
            let state = self.state.lock().expect("会话库状态锁已损坏");
            match &*state {
                StoreState::Upgrading => return Err(ApiError::StoreUpgrading),
                StoreState::Unavailable(error) => return Err(error.clone()),
                StoreState::Quiescing { .. } | StoreState::Stopped { .. } => {
                    return Err(StoreError::WriteDisabled.into());
                }
                StoreState::Ready {
                    generation,
                    store,
                    shutdown,
                } => {
                    let read = self
                        .leases
                        .clone()
                        .try_read_owned()
                        .map_err(|_| StoreError::WriteDisabled)?;
                    return Ok(self.api(*generation, store.clone(), shutdown.clone(), read));
                }
                StoreState::Unopened => self
                    .leases
                    .clone()
                    .try_read_owned()
                    .map_err(|_| StoreError::WriteDisabled)?,
            }
        };
        let opening = self.opening.clone().lock_owned().await;
        let manager = self.clone();
        // 锁与租约移入真正 worker；调用者被取消不能提前释放它们或丢失已打开的库。
        tokio::task::spawn_blocking(move || {
            let _opening = opening;
            let read = read;
            {
                let state = manager.state.lock().expect("store manager poisoned");
                match &*state {
                    StoreState::Ready {
                        generation,
                        store,
                        shutdown,
                    } => {
                        return Ok(manager.api(*generation, store.clone(), shutdown.clone(), read));
                    }
                    StoreState::Quiescing { .. } | StoreState::Stopped { .. } => {
                        return Err(StoreError::WriteDisabled.into());
                    }
                    StoreState::Upgrading => return Err(ApiError::StoreUpgrading),
                    StoreState::Unavailable(error) => return Err(error.clone()),
                    StoreState::Unopened => {}
                }
            }
            let opened = manager.open_store(create);
            match opened {
                Ok(store) => {
                    let shutdown = Arc::default();
                    let published = {
                        let mut state = manager.state.lock().expect("store manager poisoned");
                        if matches!(*state, StoreState::Stopped { .. }) {
                            Err(store)
                        } else {
                            let store = Arc::new(store);
                            *state = StoreState::Ready {
                                generation: 0,
                                store: store.clone(),
                                shutdown: Arc::clone(&shutdown),
                            };
                            Ok(store)
                        }
                    };
                    let store = match published {
                        Ok(store) => store,
                        Err(discarded) => {
                            drop(discarded);
                            return Err(StoreError::WriteDisabled.into());
                        }
                    };
                    manager.notify();
                    Ok(manager.api(0, store, shutdown, read))
                }
                Err(error) => {
                    let unknown = matches!(error, StoreError::CreationDurabilityUnknown { .. });
                    let error = ApiError::from(error);
                    if unknown {
                        let should_recover = {
                            let mut state = manager.state.lock().expect("store manager poisoned");
                            if matches!(*state, StoreState::Stopped { .. }) {
                                false
                            } else {
                                *state = StoreState::Quiescing {
                                    generation: 0,
                                    reason: RecoveryReason::CreationDurabilityUnknown,
                                    old: None,
                                };
                                true
                            }
                        };
                        if should_recover {
                            manager.recover(0);
                        }
                    }
                    // 首次打开失败（如 NotInitialized、UnsupportedVersion、LegacyStores 或权限错误）
                    // 不锁入 Unavailable：保持 Unopened，让用户在删除/归档旧库或修复权限后无需重启后台即可恢复。
                    Err(error)
                }
            }
        })
        .await
        .map_err(|_| ApiError::WorkerFailed)?
    }

    pub(crate) async fn query_store_format(
        self: &Arc<Self>,
    ) -> Result<lattice_ipc::StoreFormatStatus> {
        use crate::local::presentation;
        let mut changed = self.subscribe();
        loop {
            changed.borrow_and_update();
            let read = {
                let state = self.state.lock().expect("会话库状态锁已损坏");
                match &*state {
                    StoreState::Ready { .. } => {
                        return Ok(lattice_ipc::StoreFormatStatus::Current {
                            version: crate::current_store_format_version(),
                        });
                    }
                    StoreState::Unavailable(error) => return Err(error.clone()),
                    StoreState::Stopped { .. } => return Err(StoreError::WriteDisabled.into()),
                    StoreState::Upgrading | StoreState::Quiescing { .. } => None,
                    StoreState::Unopened => self.leases.clone().try_read_owned().ok(),
                }
            };
            let Some(read) = read else {
                changed
                    .changed()
                    .await
                    .map_err(|_| ApiError::WorkerFailed)?;
                continue;
            };
            let opening = self.opening.clone().lock_owned().await;
            let manager = self.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _opening = opening;
                let _read = read;
                {
                    let state = manager.state.lock().expect("会话库状态锁已损坏");
                    match &*state {
                        StoreState::Ready { .. } => {
                            return Some(Ok(lattice_ipc::StoreFormatStatus::Current {
                                version: crate::current_store_format_version(),
                            }));
                        }
                        StoreState::Unavailable(error) => return Some(Err(error.clone())),
                        StoreState::Stopped { .. } => {
                            return Some(Err(StoreError::WriteDisabled.into()));
                        }
                        StoreState::Upgrading | StoreState::Quiescing { .. } => return None,
                        StoreState::Unopened => {}
                    }
                }
                #[cfg(test)]
                let ops = manager.upgrade_ops.lock().unwrap().clone();
                #[cfg(test)]
                if let Some(ops) = ops {
                    return Some(
                        ops.query(&manager.layout)
                            .map(presentation::store_format)
                            .map_err(ApiError::from),
                    );
                }
                Some(
                    lattice_session::store::query_store_format(&manager.layout)
                        .map(presentation::store_format)
                        .map_err(ApiError::from),
                )
            })
            .await
            .map_err(|_| ApiError::WorkerFailed)?;
            if let Some(result) = result {
                return result;
            }
        }
    }

    pub(crate) async fn upgrade_store(
        self: &Arc<Self>,
        guard: impl UpgradeRegistration,
    ) -> Result<lattice_ipc::StoreUpgradeResult> {
        use crate::local::presentation;
        use lattice_ipc::StoreUpgradeResult as W;
        let write = loop {
            {
                let mut state = self.state.lock().expect("会话库状态锁已损坏");
                match &*state {
                    StoreState::Ready { .. } => {
                        return Ok(W::AlreadyCurrent {
                            version: crate::current_store_format_version(),
                        });
                    }
                    StoreState::Upgrading => return Err(ApiError::StoreUpgrading),
                    StoreState::Unavailable(error) => return Err(error.clone()),
                    StoreState::Quiescing { .. } | StoreState::Stopped { .. } => {
                        return Err(StoreError::WriteDisabled.into());
                    }
                    StoreState::Unopened => {
                        if let Ok(write) = self.leases.clone().try_write_owned() {
                            *state = StoreState::Upgrading;
                            break write;
                        }
                    }
                }
            }
            drop(self.opening.lock().await);
            tokio::task::yield_now().await;
        };
        self.notify();
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            // 排空登记晚于租约收尾释放，避免停机先观察到在途操作归零。
            let mut guard = guard;
            let mut lease = UpgradeLease {
                manager: manager.clone(),
                write: Some(write),
            };
            let _opening = manager.opening.clone().blocking_lock_owned();
            let result = match manager.run_upgrade() {
                UpgradeResult::AlreadyCurrent { version } => Ok(W::AlreadyCurrent { version }),
                UpgradeResult::Upgraded(report) => Ok(W::Upgraded {
                    report: presentation::upgrade_report(report),
                }),
                UpgradeResult::HardCut(info) => Ok(W::HardCut {
                    info: presentation::hard_cut(info),
                }),
                UpgradeResult::NoMigrationPath(info) => Ok(W::NoMigrationPath {
                    info: presentation::no_migration_path(info),
                }),
                UpgradeResult::BeforeCommit {
                    from_version,
                    to_version,
                    failed_version,
                    stage,
                    backup_path,
                    detail,
                    source,
                } => Ok(presentation::before_commit(
                    from_version,
                    to_version,
                    failed_version,
                    stage,
                    backup_path,
                    detail,
                    source,
                )),
                UpgradeResult::Store(error) => Err(error.into()),
                UpgradeResult::CommitUncertain {
                    from_version,
                    to_version,
                    backup_path,
                } => {
                    let result =
                        manager.verify_upgrade(&mut lease, from_version, to_version, backup_path);
                    if matches!(result, W::CommitOutcomeUnknown { .. }) {
                        guard.outcome_unknown();
                    }
                    return Ok(result);
                }
            };
            lease.finish(StoreState::Unopened);
            result
        })
        .await
        .map_err(|_| ApiError::WorkerFailed)?
    }

    fn run_upgrade(&self) -> UpgradeResult {
        #[cfg(test)]
        let ops = self.upgrade_ops.lock().unwrap().clone();
        #[cfg(test)]
        if let Some(ops) = ops {
            return ops.upgrade(&self.layout);
        }
        lattice_session::store::upgrade_store(&self.layout).into()
    }

    fn verify_upgrade(
        &self,
        lease: &mut UpgradeLease,
        from_version: u32,
        to_version: u32,
        backup_path: std::path::PathBuf,
    ) -> lattice_ipc::StoreUpgradeResult {
        use lattice_ipc::StoreUpgradeResult as W;
        let stopped = |backup_path| W::CommitOutcomeUnknown {
            from_version,
            to_version,
            backup_path,
            reason: "后台已停写，无法重开会话库核对提交结果".into(),
            store: None,
        };
        if self.is_stopped() {
            lease.finish(StoreState::Unopened);
            return stopped(backup_path);
        }
        match self.open_store(false) {
            Ok(store) => {
                if lease.finish(StoreState::Ready {
                    generation: 0,
                    store: Arc::new(store),
                    shutdown: Arc::default(),
                }) {
                    W::CommitVerifiedUpgraded {
                        from_version,
                        to_version,
                        backup_path,
                    }
                } else {
                    stopped(backup_path)
                }
            }
            Err(StoreError::UnsupportedVersion {
                ref table,
                found,
                supported,
                ..
            }) if table == "meta" && found == from_version && supported == to_version => {
                if lease.finish(StoreState::Unopened) {
                    W::CommitVerifiedNotUpgraded {
                        from_version,
                        to_version,
                        backup_path,
                    }
                } else {
                    stopped(backup_path)
                }
            }
            Err(error) => {
                let error = ApiError::from(error);
                let (reason, store) = crate::local::presentation::safe_upgrade_error(
                    error.clone(),
                    "无法重开会话库核对提交结果",
                );
                if lease.finish(StoreState::Unavailable(error)) {
                    W::CommitOutcomeUnknown {
                        from_version,
                        to_version,
                        backup_path,
                        reason,
                        store,
                    }
                } else {
                    stopped(backup_path)
                }
            }
        }
    }

    fn api(
        self: &Arc<Self>,
        generation: u64,
        store: Arc<SessionStore>,
        shutdown: Arc<AtomicBool>,
        read: OwnedRwLockReadGuard<()>,
    ) -> SessionApi {
        SessionApi::leased(
            store,
            Arc::new(StoreLease {
                generation,
                manager: Arc::downgrade(self),
                shutdown,
                _read: read,
            }),
        )
    }

    /// 停机排空超时后置位租约停机标志与会话库写闸，进入不再重开的终态。
    /// 停写的库句柄留在 `Stopped` 中随 `StoreManager` 最终释放，不在停写等待点顺带关库。
    pub(crate) async fn disable_writes(self: &Arc<Self>) {
        let store = {
            let mut state = self.state.lock().expect("store manager poisoned");
            let store = match &mut *state {
                StoreState::Stopped { .. } => return,
                StoreState::Ready {
                    store, shutdown, ..
                } => {
                    shutdown.store(true, Ordering::Release);
                    Some(store.clone())
                }
                StoreState::Quiescing { old, .. } => old.take(),
                StoreState::Unopened | StoreState::Upgrading | StoreState::Unavailable(_) => None,
            };
            *state = StoreState::Stopped {
                _store: store.clone(),
            };
            store
        };
        self.notify();
        if let Some(store) = store {
            let _ = tokio::task::spawn_blocking(move || {
                store.disable_writes();
            })
            .await;
        }
    }

    pub(crate) fn fail(self: &Arc<Self>, generation: u64) {
        let should_recover = {
            let mut state = self.state.lock().expect("store manager poisoned");
            let store = match &*state {
                StoreState::Ready {
                    generation: current,
                    store,
                    shutdown,
                } if *current == generation => {
                    shutdown.store(true, Ordering::Release);
                    store.clone()
                }
                _ => return,
            };
            *state = StoreState::Quiescing {
                generation,
                reason: RecoveryReason::Commit,
                old: Some(store),
            };
            true
        };
        if should_recover {
            self.notify();
            self.recover(generation);
        }
    }

    fn recover(self: &Arc<Self>, generation: u64) {
        let manager = self.clone();
        tokio::spawn(async move {
            // 排他租约等所有真实 worker/Owner 释放；不依赖 Arc 计数、sleep 或 abort。
            let drained = manager.leases.clone().write_owned().await;
            if manager.is_stopped() {
                drop(drained);
                manager.notify();
                return;
            }
            #[cfg(feature = "test-crash-barriers")]
            crate::turn::crash_barrier::schedule(
                "store_reopen",
                serde_json::json!({"generation":generation}),
            )
            .await;
            let worker_manager = manager.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _drained = drained;
                let (reason, old) = {
                    let mut state = worker_manager.state.lock().expect("store manager poisoned");
                    match &mut *state {
                        StoreState::Stopped { .. } => return,
                        StoreState::Quiescing {
                            generation: current,
                            reason,
                            old,
                        } if *current == generation => (*reason, old.take()),
                        _ => panic!("reopen must replace its own quiescing generation"),
                    }
                };
                drop(old);
                let opened = worker_manager
                    .open_store(matches!(reason, RecoveryReason::CreationDurabilityUnknown))
                    .map_err(ApiError::from);
                let discarded = {
                    let mut state = worker_manager.state.lock().expect("store manager poisoned");
                    if matches!(*state, StoreState::Stopped { .. }) {
                        opened.ok()
                    } else {
                        *state = match opened {
                            Ok(store) => StoreState::Ready {
                                generation: generation + 1,
                                store: Arc::new(store),
                                shutdown: Arc::default(),
                            },
                            Err(error) => StoreState::Unavailable(error),
                        };
                        None
                    }
                };
                drop(discarded);
            })
            .await;
            if result.is_err() {
                let mut state = manager.state.lock().expect("store manager poisoned");
                if !matches!(*state, StoreState::Stopped { .. }) {
                    *state = StoreState::Unavailable(ApiError::WorkerFailed);
                }
            }
            manager.notify();
        });
    }
}

#[cfg(test)]
type CreationSyncProbe = Arc<dyn Fn() -> bool + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn creation_unknown_reconfirms_parent_before_ready_and_preserves_failed_target() {
        use std::{os::unix::fs::MetadataExt, sync::atomic::AtomicUsize};
        for failures in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let layout = StateLayout::in_state_root(tmp.path());
            let manager = StoreManager::new(layout.clone());
            let attempts = Arc::new(AtomicUsize::new(0));
            *manager.creation_sync_probe.lock().unwrap() = Some(Arc::new({
                let attempts = attempts.clone();
                move || attempts.fetch_add(1, Ordering::SeqCst) < failures
            }));
            // 真实旧代租约未排空前恢复不能重开。
            let lease = manager.leases.clone().read_owned().await;
            let error = manager
                .acquire(true)
                .await
                .err()
                .expect("injected creation failure");
            assert!(
                matches!(error, ApiError::Store(ref error) if matches!(error.as_ref(), StoreError::CreationDurabilityUnknown { .. }))
            );
            let target = layout.lattice_root().join("lattice.redb");
            let inode = std::fs::metadata(&target).unwrap().ino();
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(matches!(
                *manager.state.lock().unwrap(),
                StoreState::Quiescing { .. }
            ));
            let mut updates = manager.subscribe();
            drop(lease);
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if matches!(
                        *manager.state.lock().unwrap(),
                        StoreState::Ready { .. } | StoreState::Unavailable(_)
                    ) {
                        break;
                    }
                    updates.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            assert_eq!(std::fs::metadata(&target).unwrap().ino(), inode);
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                2,
                "Ready must not bypass the parent directory barrier"
            );
            if failures == 1 {
                let api = manager.acquire(false).await.unwrap();
                assert_eq!(manager.ready_generation(), Some(1));
                assert!(
                    api.read(|r| r.list(None, 10))
                        .await
                        .unwrap()
                        .items
                        .is_empty()
                );
            } else {
                assert!(manager.acquire(false).await.is_err());
                assert!(matches!(
                    *manager.state.lock().unwrap(),
                    StoreState::Unavailable(_)
                ));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_async_reader_retains_lease_until_blocking_worker_really_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = StoreManager::new(StateLayout::in_state_root(tmp.path()));
        let api = manager.acquire(true).await.unwrap();
        let reader = api.clone();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            reader
                .read(move |read| {
                    entered_tx.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap();
                    read.list(None, 10)
                })
                .await
        });
        entered.await.unwrap();
        api.report_failure(&ApiError::WorkerFailed);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(api);
        assert!(
            manager.leases.clone().try_write_owned().is_err(),
            "actual reader still owns the generation"
        );
        assert!(matches!(
            *manager.state.lock().unwrap(),
            StoreState::Quiescing { .. }
        ));
        let mut updates = manager.subscribe();
        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if manager.acquire(false).await.is_ok() {
                    break;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_worker_panic_still_requests_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = StoreManager::new(StateLayout::in_state_root(tmp.path()));
        let api = manager.acquire(true).await.unwrap();
        let reader = api.clone();
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            reader
                .read::<()>(move |_| {
                    entered_tx.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap();
                    panic!("controlled worker failure");
                })
                .await
        });
        entered.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let mut updates = manager.subscribe();
        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), updates.changed())
            .await
            .expect("abandoned worker must report failure")
            .unwrap();
        assert!(api.shutdown().load(Ordering::Acquire));
        assert!(matches!(
            *manager.state.lock().unwrap(),
            StoreState::Quiescing { .. }
        ));
        drop(api);
    }

    #[tokio::test]
    async fn disable_writes_from_ready_marks_shutdown_blocks_store_and_stops_acquire() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = StoreManager::new(StateLayout::in_state_root(tmp.path()));
        let api = manager.acquire(true).await.expect("首次创建会话库");
        let shutdown = api.shutdown().clone();
        let store_weak = Arc::downgrade(&api.store);
        assert!(!shutdown.load(Ordering::Acquire));
        drop(api);
        assert_eq!(
            store_weak.strong_count(),
            1,
            "释放租约后应只剩 StoreManager 持有会话库句柄"
        );

        manager.disable_writes().await;

        assert!(
            shutdown.load(Ordering::Acquire),
            "Ready 停写后租约 shutdown 应已置位"
        );
        let retained = store_weak
            .upgrade()
            .expect("停写阻塞任务结束时不应顺带丢掉最后一个库引用");
        assert!(
            matches!(
                retained.with_execution_start(|| ()),
                Err(StoreError::WriteDisabled)
            ),
            "Ready 停写后底层会话库的写闸应已置位"
        );
        drop(retained);
        assert_eq!(
            store_weak.strong_count(),
            1,
            "Stopped 状态应保留库句柄直至 StoreManager 最终释放"
        );
        let err = manager
            .acquire(false)
            .await
            .err()
            .expect("Stopped 状态下 acquire 应失败");
        assert!(
            matches!(err, ApiError::Store(ref e) if matches!(e.as_ref(), StoreError::WriteDisabled)),
            "Stopped 状态下 acquire 应返回 WriteDisabled"
        );
        drop(manager);
        assert_eq!(
            store_weak.strong_count(),
            0,
            "最终释放 StoreManager 后会话库句柄应一并释放"
        );
    }

    #[tokio::test]
    async fn disable_writes_while_quiescing_disables_old_store_and_prevents_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = StoreManager::new(StateLayout::in_state_root(tmp.path()));
        let api = manager.acquire(true).await.expect("首次创建会话库");

        // WorkerFailed 触发 Quiescing 且不会自行置位旧库写闸；api 持有租约阻止恢复立即重开。
        api.report_failure(&ApiError::WorkerFailed);
        assert!(
            matches!(*manager.state.lock().unwrap(), StoreState::Quiescing { .. }),
            "汇报 WorkerFailed 后应进入 Quiescing"
        );
        assert!(
            api.store.with_execution_start(|| ()).is_ok(),
            "停写前 WorkerFailed 旧库的写闸尚未置位"
        );

        manager.disable_writes().await;

        assert!(
            matches!(
                api.store.with_execution_start(|| ()),
                Err(StoreError::WriteDisabled)
            ),
            "Quiescing 停写应置位旧库的写闸"
        );
        assert!(
            matches!(
                *manager.state.lock().unwrap(),
                StoreState::Stopped { _store: Some(_) }
            ),
            "停写后状态应为保留旧库句柄的 Stopped"
        );

        let mut updates = manager.subscribe();
        drop(api);
        tokio::time::timeout(std::time::Duration::from_secs(3), updates.changed())
            .await
            .expect("释放租约后等待中的恢复任务应退出并发送通知")
            .unwrap();

        assert!(
            matches!(
                *manager.state.lock().unwrap(),
                StoreState::Stopped { _store: Some(_) }
            ),
            "放开租约后状态仍应保持 Stopped，不能重开"
        );
        assert_eq!(manager.ready_generation(), None);
        let err = manager
            .acquire(false)
            .await
            .err()
            .expect("恢复退出后 acquire 仍应拒绝");
        assert!(
            matches!(err, ApiError::Store(ref e) if matches!(e.as_ref(), StoreError::WriteDisabled)),
            "Stopped 状态下 acquire 应返回 WriteDisabled"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disable_writes_during_initial_open_keeps_stopped_and_discards_opened_store() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(tmp.path());
        let manager = StoreManager::new(layout.clone());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Mutex::new(Some((entered_tx, release_rx)));
        *manager.creation_sync_probe.lock().unwrap() = Some(Arc::new(move || {
            if let Some((entered_tx, release_rx)) = gate.lock().unwrap().take() {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
            }
            false
        }));

        let open_task = tokio::spawn({
            let manager = manager.clone();
            async move { manager.acquire(true).await }
        });

        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("首次打开应进入 creation_sync_probe");
        })
        .await
        .unwrap();

        manager.disable_writes().await;
        assert!(
            matches!(
                *manager.state.lock().unwrap(),
                StoreState::Stopped { _store: None }
            ),
            "首次打开进行中停写应将状态置为 Stopped"
        );

        release_tx.send(()).unwrap();
        let err = open_task
            .await
            .unwrap()
            .err()
            .expect("停写后首次打开应返回错误");
        assert!(
            matches!(err, ApiError::Store(ref e) if matches!(e.as_ref(), StoreError::WriteDisabled)),
            "首次打开遇到 Stopped 应返回 WriteDisabled"
        );
        assert!(
            matches!(
                *manager.state.lock().unwrap(),
                StoreState::Stopped { _store: None }
            ),
            "打开结束后状态仍应保持 Stopped"
        );

        let reopened =
            SessionStore::open(&layout).expect("刚打开的库句柄应已被丢弃并释放底层文件锁");
        drop(reopened);
    }

    #[tokio::test]
    async fn initial_open_failure_does_not_latch_unavailable_and_recovers_after_cleanup() {
        // 1. 磁盘存在损坏或非法的 lattice.redb：首次打开失败但保持 Unopened；
        //    用户删掉旧库文件后，同一 StoreManager 实例无需重启后台即可直接新建当前版本会话库。
        let tmp = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(tmp.path());
        let db_path = layout.lattice_root().join("lattice.redb");
        std::fs::create_dir_all(layout.lattice_root()).unwrap();
        std::fs::write(&db_path, b"not-a-valid-redb-database").unwrap();
        let manager = StoreManager::new(layout.clone());
        let err = manager
            .acquire(true)
            .await
            .err()
            .expect("非法会话库文件应拒绝打开");
        assert!(
            matches!(err, ApiError::Store(_)),
            "预期返回存储打开错误，实际：{err:?}"
        );
        assert!(
            matches!(*manager.state.lock().unwrap(), StoreState::Unopened),
            "首次打开失败后应保持 Unopened，不得锁死进 Unavailable"
        );

        std::fs::remove_file(&db_path).unwrap();
        let api = manager
            .acquire(true)
            .await
            .expect("删除旧库文件后，同一 StoreManager 应能直接新建当前版本会话库");
        assert!(
            api.read(|r| r.list(None, 10))
                .await
                .unwrap()
                .items
                .is_empty()
        );
        drop(api);

        // 2. 存在旧式 sessions.git 目录：报 LegacyStores 后同样保持 Unopened，移走目录后可直接创建。
        let legacy_tmp = tempfile::tempdir().unwrap();
        let legacy_layout = StateLayout::in_state_root(legacy_tmp.path());
        let legacy_dir = legacy_layout.lattice_root().join("sessions.git");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_manager = StoreManager::new(legacy_layout);
        let legacy_err = legacy_manager
            .acquire(true)
            .await
            .err()
            .expect("存在 sessions.git 时应报 LegacyStores");
        assert!(matches!(
            legacy_err,
            ApiError::Store(ref store_err)
                if matches!(store_err.as_ref(), StoreError::LegacyStores { .. })
        ));
        assert!(matches!(
            *legacy_manager.state.lock().unwrap(),
            StoreState::Unopened
        ));
        std::fs::remove_dir_all(&legacy_dir).unwrap();
        let recovered = legacy_manager
            .acquire(true)
            .await
            .expect("清理 sessions.git 后同一 StoreManager 应直接恢复建库");
        assert!(
            recovered
                .read(|r| r.list(None, 10))
                .await
                .unwrap()
                .items
                .is_empty()
        );
    }
}

#[cfg(test)]
pub(crate) mod upgrade_tests {
    use super::*;
    use lattice_ipc::{StoreFormatStatus as WireFormat, StoreUpgradeResult as WireUpgrade};
    use std::time::Duration;

    async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("会话库协调超时")
    }

    #[tokio::test]
    async fn store_format_waits_for_quiescing_and_rejects_terminal_states() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::new(StateLayout::in_state_root(dir.path()));
        let api = manager.acquire(true).await.unwrap();
        manager.fail(0);
        assert!(
            matches!(manager.upgrade_store(()).await, Err(ApiError::Store(e)) if matches!(*e, StoreError::WriteDisabled))
        );
        let query = manager.query_store_format();
        tokio::pin!(query);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut query)
                .await
                .is_err()
        );
        drop(api);
        assert_eq!(
            bounded(query).await.unwrap(),
            WireFormat::Current {
                version: crate::current_store_format_version(),
            }
        );
        manager.disable_writes().await;
        assert!(
            matches!(bounded(manager.query_store_format()).await, Err(ApiError::Store(e)) if matches!(*e, StoreError::WriteDisabled))
        );
        assert!(
            matches!(bounded(manager.upgrade_store(())).await, Err(ApiError::Store(e)) if matches!(*e, StoreError::WriteDisabled))
        );
        let unavailable = StoreManager::new(StateLayout::in_state_root(dir.path()));
        *unavailable.state.lock().unwrap() = StoreState::Unavailable(ApiError::WorkerFailed);
        assert!(matches!(
            bounded(unavailable.query_store_format()).await,
            Err(ApiError::WorkerFailed)
        ));
        assert!(matches!(
            bounded(unavailable.upgrade_store(())).await,
            Err(ApiError::WorkerFailed)
        ));
    }

    pub(crate) fn create_test_session(
        layout: &StateLayout,
        corrupt: bool,
    ) -> lattice_conversation::SessionId {
        use lattice_session::store::{EffectiveProfile, NodeId, NodeRef, SessionSettings};
        let store = SessionStore::create(layout).unwrap();
        let sid = lattice_local::new_session_id();
        let settings = SessionSettings {
            node_names: vec![],
            profile: EffectiveProfile {
                agent_name: lattice_session::AgentName::parse("测试").unwrap(),
                description: None,
                default_model: None,
                default_effort: None,
                timeout_secs: Default::default(),
                retry: Default::default(),
            },
            system_prompt: Some("保留的会话设置".into()),
            model: None,
            effort: None,
        };
        store
            .create_session(
                &store.try_lock_session(sid).unwrap(),
                crate::LocalWorkspaceRoot::from_path(layout.lattice_root().parent().unwrap())
                    .unwrap()
                    .project_path(),
                settings,
                chrono::Utc::now(),
            )
            .unwrap();
        if corrupt {
            store
                .edit_test_node(
                    NodeRef {
                        session_id: sid,
                        node: NodeId(0),
                    },
                    |value| {
                        *value = serde_json::json!({"kind":"secret-body"});
                    },
                )
                .unwrap();
        }
        sid
    }

    struct Fixed(Mutex<Option<UpgradeResult>>);
    impl StoreUpgradeOps for Fixed {
        fn upgrade(&self, _: &StateLayout) -> UpgradeResult {
            self.0.lock().unwrap().take().unwrap()
        }
    }

    #[tokio::test]
    async fn upgrade_rejection_releases_state_and_commit_uncertain_reopens_real_store() {
        use lattice_session::store::{
            HardCutInfo, UpgradeFailureStage, rewrite_test_store_meta_version,
        };
        let current = crate::current_store_format_version();
        for version in [10, current] {
            let dir = tempfile::tempdir().unwrap();
            let layout = StateLayout::in_state_root(dir.path());
            let sid = create_test_session(&layout, false);
            if version == 10 {
                rewrite_test_store_meta_version(&layout, 10).unwrap();
            }
            let backup = layout.lattice_root().join("lattice.redb.v10.bak");
            let old_backup = layout.lattice_root().join("lattice.redb.v9.bak");
            std::fs::write(&backup, "本次副本".as_bytes()).unwrap();
            std::fs::write(&old_backup, "更早副本".as_bytes()).unwrap();
            let manager = StoreManager::new(layout);
            *manager.upgrade_ops.lock().unwrap() = Some(Arc::new(Fixed(Mutex::new(Some(
                UpgradeResult::CommitUncertain {
                    from_version: 10,
                    to_version: current,
                    backup_path: backup.clone(),
                },
            )))));
            let result = manager.upgrade_store(()).await.unwrap();
            if version == current {
                assert_eq!(
                    result,
                    WireUpgrade::CommitVerifiedUpgraded {
                        from_version: 10,
                        to_version: current,
                        backup_path: backup.clone()
                    }
                );
                assert_eq!(manager.ready_generation(), Some(0));
                assert_eq!(
                    manager
                        .acquire(false)
                        .await
                        .unwrap()
                        .read(|r| r.list(None, 10))
                        .await
                        .unwrap()
                        .items[0]
                        .session_id,
                    sid
                );
            } else {
                assert_eq!(
                    result,
                    WireUpgrade::CommitVerifiedNotUpgraded {
                        from_version: 10,
                        to_version: current,
                        backup_path: backup.clone()
                    }
                );
                assert!(matches!(
                    *manager.state.lock().unwrap(),
                    StoreState::Unopened
                ));
                assert!(matches!(
                    manager.query_store_format().await.unwrap(),
                    WireFormat::NoMigrationPath { .. }
                ));
            }
            assert_eq!(std::fs::read(backup).unwrap(), "本次副本".as_bytes());
            assert_eq!(std::fs::read(old_backup).unwrap(), "更早副本".as_bytes());
        }
        let dir = tempfile::tempdir().unwrap();
        let layout = StateLayout::in_state_root(dir.path());
        drop(SessionStore::create(&layout).unwrap());
        let manager = StoreManager::new(layout);
        for result in [
            UpgradeResult::HardCut(HardCutInfo {
                from_version: 11,
                to_version: 13,
                cut_version: 13,
                reason: "无法转换",
            }),
            UpgradeResult::BeforeCommit {
                from_version: 11,
                to_version: 13,
                failed_version: 11,
                stage: UpgradeFailureStage::Backup,
                backup_path: None,
                detail: "副本写出失败".into(),
                source: None,
            },
            UpgradeResult::BeforeCommit {
                from_version: 11,
                to_version: 13,
                failed_version: 13,
                stage: UpgradeFailureStage::Transform,
                backup_path: Some("/tmp/backup".into()),
                detail: "转换失败".into(),
                source: None,
            },
        ] {
            *manager.upgrade_ops.lock().unwrap() = Some(Arc::new(Fixed(Mutex::new(Some(result)))));
            manager.upgrade_store(()).await.unwrap();
            assert!(matches!(
                *manager.state.lock().unwrap(),
                StoreState::Unopened
            ));
            assert_eq!(
                manager.query_store_format().await.unwrap(),
                WireFormat::Current { version: current }
            );
        }
        manager.acquire(true).await.unwrap();
        assert_eq!(
            manager.upgrade_store(()).await.unwrap(),
            WireUpgrade::AlreadyCurrent { version: current }
        );
    }
    struct Gate {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        result: Mutex<Option<UpgradeResult>>,
        panic: bool,
    }
    impl Gate {
        fn wait(&self) {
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
                .recv_timeout(Duration::from_secs(5))
                .expect("阻塞 worker 未收到放行");
            assert!(!self.panic, "注入升级 worker 失败");
        }
    }
    impl StoreUpgradeOps for Gate {
        fn query(
            &self,
            layout: &StateLayout,
        ) -> lattice_session::store::Result<lattice_session::store::StoreFormatStatus> {
            self.wait();
            lattice_session::store::query_store_format(layout)
        }
        fn upgrade(&self, _: &StateLayout) -> UpgradeResult {
            self.wait();
            self.result.lock().unwrap().take().unwrap()
        }
    }
    fn gate(
        manager: &StoreManager,
        result: UpgradeResult,
        panic: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (tx, entered) = tokio::sync::oneshot::channel();
        let (release, rx) = std::sync::mpsc::channel();
        *manager.upgrade_ops.lock().unwrap() = Some(Arc::new(Gate {
            entered: Mutex::new(Some(tx)),
            release: Mutex::new(rx),
            result: Mutex::new(Some(result)),
            panic,
        }));
        (entered, release)
    }

    #[tokio::test]
    async fn cancelled_store_workers_keep_leases_until_finished_and_panic_wakes_waiters() {
        let current = crate::current_store_format_version();
        for (query, panic) in [(true, false), (false, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let layout = StateLayout::in_state_root(dir.path());
            drop(SessionStore::create(&layout).unwrap());
            let manager = StoreManager::new(layout);
            let (entered, release) = gate(
                &manager,
                UpgradeResult::AlreadyCurrent { version: current },
                panic,
            );
            let task = tokio::spawn({
                let manager = manager.clone();
                async move {
                    if query {
                        manager.query_store_format().await.map(|_| ())
                    } else {
                        manager.upgrade_store(()).await.map(|_| ())
                    }
                }
            });
            bounded(entered).await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(
                manager.opening.try_lock().is_err(),
                "上层取消不应释放 opening 锁"
            );
            assert!(
                manager.leases.clone().try_write_owned().is_err(),
                "阻塞 worker 必须继续持有租约"
            );
            if !query {
                assert!(matches!(
                    manager.acquire(false).await,
                    Err(ApiError::StoreUpgrading)
                ));
            }
            let mut changed = manager.subscribe();
            release.send(()).unwrap();
            if !query {
                bounded(changed.changed()).await.unwrap();
            }
            bounded(async {
                let _opening = manager.opening.lock().await;
            })
            .await;
            assert!(manager.leases.clone().try_write_owned().is_ok());
            if panic {
                assert!(matches!(
                    *manager.state.lock().unwrap(),
                    StoreState::Unavailable(ApiError::WorkerFailed)
                ));
                assert!(matches!(
                    bounded(manager.query_store_format()).await,
                    Err(ApiError::WorkerFailed)
                ));
            } else {
                assert!(matches!(
                    *manager.state.lock().unwrap(),
                    StoreState::Unopened
                ));
                *manager.upgrade_ops.lock().unwrap() = None;
                manager.acquire(true).await.unwrap();
                assert_eq!(
                    manager.upgrade_store(()).await.unwrap(),
                    WireUpgrade::AlreadyCurrent { version: current }
                );
            }
        }
    }

    #[tokio::test]
    async fn uncertain_commit_corruption_is_redacted_and_stop_preserves_backups() {
        for stopped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let layout = StateLayout::in_state_root(dir.path());
            create_test_session(&layout, !stopped);
            let backup = layout.lattice_root().join("lattice.redb.v10.bak");
            let old = layout.lattice_root().join("lattice.redb.v9.bak");
            std::fs::write(&backup, "本次副本").unwrap();
            std::fs::write(&old, "更早副本").unwrap();
            let manager = StoreManager::new(layout);
            let (entered, release) = gate(
                &manager,
                UpgradeResult::CommitUncertain {
                    from_version: 10,
                    to_version: 13,
                    backup_path: backup.clone(),
                },
                false,
            );
            let task = tokio::spawn({
                let manager = manager.clone();
                async move { manager.upgrade_store(()).await }
            });
            bounded(entered).await.unwrap();
            if stopped {
                manager.disable_writes().await;
            }
            release.send(()).unwrap();
            let result = bounded(task).await.unwrap().unwrap();
            assert!(!format!("{result:?}").contains("secret-body"));
            assert!(
                !serde_json::to_string(&result)
                    .unwrap()
                    .contains("secret-body")
            );
            let WireUpgrade::CommitOutcomeUnknown {
                from_version,
                to_version,
                backup_path,
                store,
                reason,
            } = result
            else {
                panic!("重开失败必须报告结果未知")
            };
            assert_eq!(
                (from_version, to_version, backup_path),
                (10, 13, backup.clone())
            );
            if stopped {
                assert!(store.is_none());
                assert_eq!(reason, "后台已停写，无法重开会话库核对提交结果");
                assert!(manager.is_stopped());
            } else {
                assert!(
                    matches!(store.as_deref(), Some(lattice_ipc::StoreDiagnostic::Corruption { table, .. }) if table == "nodes")
                );
                assert!(matches!(
                    *manager.state.lock().unwrap(),
                    StoreState::Unavailable(_)
                ));
            }
            assert_eq!(std::fs::read(backup).unwrap(), "本次副本".as_bytes());
            assert_eq!(std::fs::read(old).unwrap(), "更早副本".as_bytes());
        }
    }
}
