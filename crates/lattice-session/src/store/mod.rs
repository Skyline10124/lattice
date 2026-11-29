// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 全局同步会话库。事务调用由组合层置于阻塞执行边界。
//! 句柄独占文件；提交错误后停止所有写入，调用方必须释放读视图并关闭重开。

mod binding;
mod close;
mod codec;
mod config;
mod hex_digest;
mod input;
mod local;
mod migrations;
mod open;
mod read;
mod settings;
mod types;
mod upgrade;
mod validate;
mod write;
pub use binding::{BindingIdentity, InvocationBinding};
pub use close::{
    bound_provider_diagnostic, first_stopping_cause, prepare_terminal, resolve_attempt,
    resolve_slot, resolve_step, retry_notices, step_stop_cause, stops_batch,
};
use codec::Records;
pub use input::{TurnInput, TurnInputPart, validate_turn_input_batch};
use lattice_conversation::{SessionId, TurnId};
use lattice_store::{FlockGuard, StateLayout};
pub use open::detect_legacy_stores;
#[cfg(feature = "test-utils")]
pub use open::with_test_creation_sync_probe;
pub use settings::*;
use std::{path::PathBuf, sync::Mutex};
pub use types::*;
pub use upgrade::{
    BackupCleanupFailure, HardCutInfo, NoMigrationPathInfo, NoMigrationReason, StoreFormatStatus,
    UpgradeError, UpgradeFailureStage, UpgradeOutcome, UpgradePlan, UpgradeReport,
    query_store_format, upgrade_store,
};

/// 当前编译进本二进制所支持的会话库格式版本号。
pub const fn current_format_version() -> u32 {
    codec::VERSION
}

pub struct SessionStore {
    db: redb::Database,
    layout: StateLayout,
    path: PathBuf,
    write_disabled: Mutex<bool>,
}
/// 在观察锁中取得后即可释放观察锁；解码与传输在锁外进行。
pub struct SessionRead {
    tx: redb::ReadTransaction,
    path: PathBuf,
}
#[derive(Debug)]
pub struct SessionExecutionLock {
    guard: FlockGuard,
    session_id: SessionId,
}
impl SessionExecutionLock {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }
}

impl SessionStore {
    /// 测试在已打开的库中注入节点编码损坏，核验读取投影的实际依赖。
    #[cfg(any(test, feature = "test-utils"))]
    pub fn edit_test_node(
        &self,
        node: NodeRef,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> Result<()> {
        use redb::ReadableTable;

        let tx = self.db.begin_write()?;
        {
            let mut nodes = tx.open_table(codec::NODES).map_err(codec::table_error)?;
            let key = codec::node_key(node.session_id, node.node);
            let mut wire: serde_json::Value = codec::decode(
                "nodes",
                &node.node.0.to_string(),
                nodes
                    .get(key.as_slice())?
                    .ok_or_else(|| missing("node", node.node.0))?
                    .value(),
            )?;
            edit(&mut wire);
            nodes.insert(key.as_slice(), codec::encode(&wire)?.as_slice())?;
        }
        tx.commit().map_err(commit_error)
    }

    /// 在提交健康锁内同步交接已经准备好的执行责任。
    /// 回调只能交给现有监督任务，不得 I/O、await 或等待其他锁。
    pub fn with_execution_start<T>(&self, start: impl FnOnce() -> T) -> Result<T> {
        let _health = self.execution_health()?;
        Ok(start())
    }

    /// 置位写闸，等待正在进行的提交结束后阻止后续全部写入；重复调用幂等。
    pub fn disable_writes(&self) {
        #[cfg(test)]
        if matches!(
            self.write_disabled.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            write_probe(WriteStage::HealthLockContended);
        }
        let mut disabled = self
            .write_disabled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *disabled = true;
    }

    fn execution_health(&self) -> Result<std::sync::MutexGuard<'_, bool>> {
        #[cfg(test)]
        if matches!(
            self.write_disabled.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            write_probe(WriteStage::HealthLockContended);
        }
        let disabled = self
            .write_disabled
            .lock()
            .map_err(|_| StoreError::WriteDisabled)?;
        if *disabled {
            return Err(StoreError::WriteDisabled);
        }
        Ok(disabled)
    }
}

fn invalid(field: &'static str, detail: &str) -> StoreError {
    StoreError::InvalidInput {
        field,
        detail: detail.into(),
    }
}
fn corrupt(table: &str, key: &str, detail: &str) -> StoreError {
    StoreError::Corruption {
        table: table.into(),
        key: key.into(),
        detail: detail.into(),
    }
}
fn transition(turn_id: TurnId, detail: &str) -> StoreError {
    StoreError::InvalidTransition {
        turn_id,
        detail: detail.into(),
    }
}
fn missing(kind: &'static str, id: impl ToString) -> StoreError {
    StoreError::NotFound {
        kind,
        id: id.to_string(),
    }
}
fn next_sequence(value: u64, kind: &'static str) -> Result<u64> {
    value
        .checked_add(1)
        .ok_or(StoreError::SequenceExhausted { kind })
}
fn commit_failure_kind(source: &redb::CommitError) -> CommitFailureKind {
    if matches!(source, redb::CommitError::TransactionPoisoned) {
        CommitFailureKind::TransactionPoisoned
    } else {
        CommitFailureKind::OutcomeUnknown
    }
}
fn commit_error(source: redb::CommitError) -> StoreError {
    let kind = commit_failure_kind(&source);
    StoreError::CommitFailed { kind, source }
}

fn commit_transaction(tx: redb::WriteTransaction) -> std::result::Result<(), redb::CommitError> {
    #[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
    let injected = if hit(FaultPoint::Poisoned) {
        Some(redb::CommitError::TransactionPoisoned)
    } else if hit(FaultPoint::UnknownBefore) {
        Some(redb::CommitError::Storage(redb::StorageError::Io(
            injected_io(),
        )))
    } else {
        None
    };
    #[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
    let committed = if let Some(error) = injected {
        drop(tx);
        Err(error)
    } else {
        tx.commit()
    };
    #[cfg(not(any(test, feature = "test-utils", feature = "test-crash-barriers")))]
    let committed = tx.commit();
    #[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
    let committed = if committed.is_ok() && hit(FaultPoint::UnknownAfter) {
        Err(redb::CommitError::Storage(redb::StorageError::Io(
            injected_io(),
        )))
    } else {
        committed
    };
    committed
}

#[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaultPoint {
    #[cfg(test)]
    Probe,
    #[cfg(test)]
    CreateCommit,
    #[cfg(test)]
    BeforeRename,
    #[cfg(test)]
    AfterRename,
    #[cfg(test)]
    Cleanup,
    #[cfg(test)]
    UpgradeBackupWrite,
    #[cfg(test)]
    UpgradeOldBackupRemove,
    Poisoned,
    UnknownBefore,
    UnknownAfter,
}
/// 下游只在同步存储闭包中注入；不跨线程或 await 传播。
#[cfg(any(feature = "test-utils", feature = "test-crash-barriers"))]
#[derive(Clone, Copy)]
pub enum TestCommitFault {
    Poisoned,
    UnknownBefore,
    UnknownAfter,
}
#[cfg(any(feature = "test-utils", feature = "test-crash-barriers"))]
pub fn with_test_commit_fault<T>(fault: TestCommitFault, operation: impl FnOnce() -> T) -> T {
    with_fault(
        match fault {
            TestCommitFault::Poisoned => FaultPoint::Poisoned,
            TestCommitFault::UnknownBefore => FaultPoint::UnknownBefore,
            TestCommitFault::UnknownAfter => FaultPoint::UnknownAfter,
        },
        operation,
    )
}
#[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
thread_local! {static FAULT:std::cell::Cell<Option<FaultPoint>>=const {std::cell::Cell::new(None)};}
#[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
fn with_fault<T>(point: FaultPoint, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<FaultPoint>);
    impl Drop for Reset {
        fn drop(&mut self) {
            FAULT.set(self.0);
        }
    }
    let _reset = Reset(FAULT.replace(Some(point)));
    f()
}
#[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
fn hit(point: FaultPoint) -> bool {
    FAULT.with(|f| {
        if f.get() == Some(point) {
            f.set(None);
            true
        } else {
            false
        }
    })
}
#[cfg(any(test, feature = "test-utils", feature = "test-crash-barriers"))]
fn injected_io() -> std::io::Error {
    std::io::Error::other("injected failure")
}
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteStage {
    HealthLockContended,
    BeforeCommit,
    CommitReturned,
}
#[cfg(test)]
type WriteProbe = Box<dyn Fn(WriteStage)>;
#[cfg(test)]
thread_local! { static WRITE_PROBE: std::cell::RefCell<Option<WriteProbe>> = const { std::cell::RefCell::new(None) }; }
#[cfg(test)]
fn write_probe(stage: WriteStage) {
    WRITE_PROBE.with(|probe| {
        if let Some(probe) = &*probe.borrow() {
            probe(stage);
        }
    });
}
#[cfg(test)]
fn with_write_probe<T>(probe: impl Fn(WriteStage) + 'static, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<WriteProbe>);
    impl Drop for Reset {
        fn drop(&mut self) {
            WRITE_PROBE.with(|p| {
                p.replace(self.0.take());
            });
        }
    }
    let _reset = Reset(WRITE_PROBE.with(|p| p.replace(Some(Box::new(probe)))));
    f()
}
#[cfg(test)]
mod tests;

/// 仅供测试在关闭的会话库上改写元信息版本，构造旧版或更新版本夹具。
#[cfg(any(test, feature = "test-utils"))]
pub fn rewrite_test_store_meta_version(layout: &StateLayout, version: u32) -> Result<()> {
    let db = redb::Database::open(layout.lattice_root().join("lattice.redb"))?;
    let tx = db.begin_write()?;
    {
        let mut meta = tx.open_table(codec::META).map_err(codec::table_error)?;
        for (key, value) in [
            ("store_kind", serde_json::json!("lattice-session")),
            ("store_format_version", serde_json::json!(version)),
        ] {
            let mut bytes = codec::encode(&value)?;
            bytes[..4].copy_from_slice(&version.to_be_bytes());
            meta.insert(key, bytes.as_slice())?;
        }
    }
    tx.commit().map_err(commit_error)
}
