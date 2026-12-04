// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Linux `flock` primitives with a per-process registry (ADR 0005 §5).
//!
//! 会话执行锁（`SessionExecutionLock`）与会话库首次创建锁都是 XDG 状态布局下普通文件上的
//! `flock(2)` 锁。没有 PID 文件、心跳、超时、mtime、抢锁或陈旧持有者协议：进程退出时由内核
//! 释放锁。
//!
//! ## Two same-process semantics
//!
//! `flock` conflicts with itself across two open file descriptions *even in
//! one process*, so the registry mediates every acquisition:
//!
//! - [`acquire_flock`] 是**独立操作锁**，供会话执行锁使用：没有现成 guard 的获取就是一次新
//!   操作，同一进程内也是如此。共享操作可以并存，独占操作与任何现有操作冲突；所有权从不由
//!   线程或任务身份推定。
//! - [`acquire_flock_strict`] 是**严格互斥锁**，供会话库首次创建锁使用：同一进程内两个独立
//!   操作也必须串行，第二次获取在 condvar 上等待（阻塞）或返回 `Busy`（非阻塞），不会嵌套。
//!   阻塞的严格等待者按票号 **FIFO** 获锁，刚释放锁的写者不能插到已排队的等待者前面。
//!
//! In both modes the OS lock is taken once per process hold and released when
//! the last guard drops. The registry is keyed by the lock path as
//! constructed by [`crate::StateLayout`]; callers must not address one lock
//! file through multiple spellings (e.g. a symlinked state root).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use crate::StoreError;

/// Lock strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// Observation / coherent read.
    Shared,
    /// Mutation.
    Exclusive,
}

/// Whether to wait for a conflicting hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocking {
    /// Block until the lock is grantable.
    Block,
    /// Return [`StoreError::Busy`] instead of waiting.
    NonBlocking,
}

enum LockEntry {
    Operation(OperationEntry),
    Strict(StrictEntry),
}

struct OperationEntry {
    /// 仅当 `holders > 0` 时为 `Some(File)`，保存当前持有内核锁的文件描述。
    file: Option<File>,
    /// `holders > 0` 时的持有模式。
    mode: LockMode,
    /// 当前进程内活跃的 `FlockGuard` 数量。
    holders: usize,
    /// 是否有 1 个线程正在锁外执行独占锁的文件打开与 `flock`。
    acquiring_exclusive: bool,
    /// 正在锁外执行共享锁的文件打开与 `flock` 的线程数。
    acquiring_shared: usize,
    /// 阻塞在 `notify` 上等待同进程冲突解除的线程数；非零时保留条目。
    waiters: usize,
    notify: Arc<Condvar>,
}

struct StrictEntry {
    /// 缓存已打开的锁文件：首次打开后保存在条目中，`acquiring` 期间通过 `take()`
    /// 取出到锁外执行 `flock`，完成后放回。
    file: Option<File>,
    /// 当前是否有 `FlockGuard` 持有该锁。
    held: bool,
    /// 当前当值票号线程是否正在锁外打开文件或执行 `flock`。
    acquiring: bool,
    /// 正在队列中等待各自票号的线程数；非零时保留条目以维持票号连续性。
    waiters: usize,
    /// 下一个待发放票号；创建条目的首个获取者隐式持有票号 0，故初始为 1。
    next_ticket: u64,
    /// 当前允许获取或持有的唯一票号。
    serving: u64,
    notify: Arc<Condvar>,
}

fn registry() -> &'static Mutex<HashMap<PathBuf, LockEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, LockEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn registry_lock() -> MutexGuard<'static, HashMap<PathBuf, LockEntry>> {
    registry().lock().unwrap_or_else(|e| e.into_inner())
}

/// RAII flock guard. Releases the process-wide hold on drop; the final drop
/// unlocks the kernel lock and wakes any strict waiters.
#[derive(Debug)]
pub struct FlockGuard {
    path: PathBuf,
    mode: LockMode,
}

impl FlockGuard {
    /// The lock file this guard holds.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The strength of the lock this guard holds.
    pub fn mode(&self) -> LockMode {
        self.mode
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        let mut map = registry_lock();
        let mut notify_to_wake: Option<Arc<Condvar>> = None;
        let mut file_to_close: Option<File> = None;
        let mut remove_entry = false;

        match map.get_mut(&self.path) {
            Some(LockEntry::Operation(entry)) => {
                debug_assert!(entry.holders > 0 && !entry.acquiring_exclusive);
                entry.holders -= 1;
                if entry.holders == 0 {
                    let file = entry
                        .file
                        .take()
                        .expect("已持有的操作锁条目必须包含打开的文件");
                    // 尽力释放内核锁：`LOCK_UN` 只在内核中摘除当前文件描述的锁记录，不会等待外部进程；
                    // 在释放 `REGISTRY` 前解锁，避免其他线程观察到空闲后在内核中撞上尚未释放的旧锁。
                    unsafe {
                        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                    }
                    file_to_close = Some(file);
                    if entry.acquiring_shared == 0 {
                        if entry.waiters == 0 {
                            remove_entry = true;
                        } else {
                            notify_to_wake = Some(Arc::clone(&entry.notify));
                        }
                    }
                }
            }
            Some(LockEntry::Strict(entry)) => {
                debug_assert!(entry.held && !entry.acquiring);
                let file = entry
                    .file
                    .as_ref()
                    .expect("已持有的严格锁条目必须包含打开的文件");
                // 同上：先解除内核锁再推进票号并唤醒队列中的下一位等待者。
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
                entry.held = false;
                entry.serving += 1;
                if entry.waiters == 0 {
                    remove_entry = true;
                } else {
                    notify_to_wake = Some(Arc::clone(&entry.notify));
                }
            }
            None => {}
        }

        let removed_entry = if remove_entry {
            map.remove(&self.path)
        } else {
            None
        };
        drop(map);
        drop(file_to_close);
        drop(removed_entry);
        if let Some(notify) = notify_to_wake {
            notify.notify_all();
        }
    }
}

/// Acquire an independent operation `flock` on `path`, creating the file (and
/// parent directories) on demand.
///
/// See the module docs for the conflict rules. `Busy` is returned for a
/// non-blocking acquire that conflicts with another operation or process.
/// Blocking acquisitions wait for a conflicting same-process operation to
/// release instead of treating it as an implicit re-entry.
pub fn acquire_flock(
    path: &Path,
    mode: LockMode,
    blocking: Blocking,
) -> Result<FlockGuard, StoreError> {
    let mut map = registry_lock();
    loop {
        match map.get_mut(path) {
            Some(LockEntry::Strict(_)) => {
                return Err(StoreError::Lock {
                    operation: "acquiring an operation lock over a strict lock",
                    path: path.to_path_buf(),
                    source: std::io::Error::other("lock file used with mixed semantics"),
                });
            }
            None => {
                map.insert(
                    path.to_path_buf(),
                    LockEntry::Operation(OperationEntry {
                        file: None,
                        mode,
                        holders: 0,
                        acquiring_exclusive: mode == LockMode::Exclusive,
                        acquiring_shared: usize::from(mode == LockMode::Shared),
                        waiters: 0,
                        notify: Arc::new(Condvar::new()),
                    }),
                );
                break;
            }
            Some(LockEntry::Operation(entry)) => {
                // 独立的共享操作可以并存；必须已有真实持锁的内核共享锁才能直接复用。
                if mode == LockMode::Shared && entry.holders > 0 && entry.mode == LockMode::Shared {
                    entry.holders += 1;
                    return Ok(FlockGuard {
                        path: path.to_path_buf(),
                        mode,
                    });
                }
                // 条目因等待者被保留但当前既无持有者也无在途获取者：由本次调用接手发起获取。
                if entry.holders == 0 && !entry.acquiring_exclusive && entry.acquiring_shared == 0 {
                    if mode == LockMode::Exclusive {
                        entry.acquiring_exclusive = true;
                    } else {
                        entry.acquiring_shared = 1;
                    }
                    break;
                }
                // 已有其他线程在锁外获取共享锁时，非阻塞共享获取独立打开新文件描述并向内核探测
                // `LOCK_SH | LOCK_NB`：避免两个并发非阻塞读者因打开窗口误报 Busy，同时在外部进程持
                // 独占锁时立刻由内核返回 EWOULDBLOCK。
                if mode == LockMode::Shared
                    && blocking == Blocking::NonBlocking
                    && entry.holders == 0
                    && !entry.acquiring_exclusive
                    && entry.acquiring_shared > 0
                {
                    entry.acquiring_shared += 1;
                    break;
                }
                if blocking == Blocking::NonBlocking {
                    return Err(StoreError::Busy {
                        path: path.to_path_buf(),
                    });
                }
                entry.waiters += 1;
                let notify = Arc::clone(&entry.notify);
                map = notify.wait(map).unwrap_or_else(|e| e.into_inner());
                let Some(LockEntry::Operation(entry)) = map.get_mut(path) else {
                    unreachable!("存在操作锁等待者期间，条目必须保留为操作锁变体");
                };
                entry.waiters -= 1;
            }
        }
    }
    // 释放全局互斥量后再打开文件并调用 `flock`，避免等待外部进程时阻塞其他路径的操作与释放。
    drop(map);

    let result = open_and_flock(path, mode, blocking);

    let mut map = registry_lock();
    let Some(LockEntry::Operation(entry)) = map.get_mut(path) else {
        unreachable!("在途获取期间，操作锁条目必须保留在注册表中");
    };

    match mode {
        LockMode::Exclusive => {
            debug_assert!(
                entry.acquiring_exclusive && entry.holders == 0 && entry.acquiring_shared == 0
            );
            entry.acquiring_exclusive = false;
            match result {
                Ok(file) => {
                    entry.file = Some(file);
                    entry.mode = LockMode::Exclusive;
                    entry.holders = 1;
                    drop(map);
                    Ok(FlockGuard {
                        path: path.to_path_buf(),
                        mode: LockMode::Exclusive,
                    })
                }
                Err(err) => {
                    let (removed, notify) = if entry.waiters == 0 {
                        (map.remove(path), None)
                    } else {
                        (None, Some(Arc::clone(&entry.notify)))
                    };
                    drop(map);
                    drop(removed);
                    if let Some(notify) = notify {
                        notify.notify_all();
                    }
                    Err(err)
                }
            }
        }
        LockMode::Shared => {
            debug_assert!(!entry.acquiring_exclusive && entry.acquiring_shared > 0);
            entry.acquiring_shared -= 1;
            match result {
                Ok(file) => {
                    if entry.holders == 0 {
                        entry.file = Some(file);
                        entry.mode = LockMode::Shared;
                        entry.holders = 1;
                        let notify = if entry.waiters > 0 {
                            Some(Arc::clone(&entry.notify))
                        } else {
                            None
                        };
                        drop(map);
                        if let Some(notify) = notify {
                            notify.notify_all();
                        }
                    } else {
                        debug_assert_eq!(entry.mode, LockMode::Shared);
                        entry.holders += 1;
                        drop(map);
                        // Linux `flock` 绑定到各自的打开文件描述；关闭本线程多余句柄不影响条目句柄持有的共享锁。
                        drop(file);
                    }
                    Ok(FlockGuard {
                        path: path.to_path_buf(),
                        mode: LockMode::Shared,
                    })
                }
                Err(err) => {
                    let (removed, notify) = if entry.holders == 0 && entry.acquiring_shared == 0 {
                        if entry.waiters == 0 {
                            (map.remove(path), None)
                        } else {
                            (None, Some(Arc::clone(&entry.notify)))
                        }
                    } else {
                        (None, None)
                    };
                    drop(map);
                    drop(removed);
                    if let Some(notify) = notify {
                        notify.notify_all();
                    }
                    Err(err)
                }
            }
        }
    }
}

/// 在 `path` 上取得严格独占 `flock`：同进程的多次获取串行（等待或 `Busy`），不嵌套。用于
/// 会话库首次创建锁，保证同进程内两个独立创建操作不会重叠。
///
/// Waiting is **FIFO**. A blocking acquisition takes a ticket and is granted
/// strictly in arrival order, so a thread that just released cannot barge back
/// in ahead of threads already queued behind it. Without this, a condvar
/// broadcast lets whichever thread first wins the registry mutex proceed, and
/// a hot writer starves its peers: #139-A's first qualification measured 313
/// consecutive losses and a 42.69 s worst single acquisition under eight
/// concurrent writers. Cross-process exclusion is still the kernel `flock`;
/// the queue only orders this process's contenders.
///
/// A non-blocking acquisition never joins the queue — it would jump it — so it
/// reports `Busy` whenever the lock is held or anyone is already waiting.
pub fn acquire_flock_strict(path: &Path, blocking: Blocking) -> Result<FlockGuard, StoreError> {
    let mut map = registry_lock();

    let (cached_file, os_blocking) = match map.get_mut(path) {
        Some(LockEntry::Operation(_)) => {
            return Err(StoreError::Lock {
                operation: "acquiring a strict lock over an operation lock",
                path: path.to_path_buf(),
                source: std::io::Error::other("lock file used with mixed semantics"),
            });
        }
        None => {
            // 首个获取者隐式持有票号 0，后续等待者从票号 1 开始按 FIFO 排队。
            map.insert(
                path.to_path_buf(),
                LockEntry::Strict(StrictEntry {
                    file: None,
                    held: false,
                    acquiring: true,
                    waiters: 0,
                    next_ticket: 1,
                    serving: 0,
                    notify: Arc::new(Condvar::new()),
                }),
            );
            (None, blocking)
        }
        Some(LockEntry::Strict(entry)) => {
            if blocking == Blocking::NonBlocking {
                return Err(StoreError::Busy {
                    path: path.to_path_buf(),
                });
            }
            let ticket = entry.next_ticket;
            entry.next_ticket += 1;
            entry.waiters += 1;
            let cached_file = loop {
                let Some(LockEntry::Strict(entry)) = map.get_mut(path) else {
                    unreachable!("存在严格锁等待者期间，条目必须保留为严格锁变体");
                };
                if !entry.held && !entry.acquiring && entry.serving == ticket {
                    entry.waiters -= 1;
                    entry.acquiring = true;
                    break entry.file.take();
                }
                let notify = Arc::clone(&entry.notify);
                map = notify.wait(map).unwrap_or_else(|e| e.into_inner());
            };
            (cached_file, Blocking::Block)
        }
    };
    // 释放全局互斥量后再执行文件打开与 `flock`，保证首次获取与排队接棒均不阻塞其他路径。
    drop(map);

    #[cfg(test)]
    trigger_strict_acquire_pause(path);

    let result = acquire_strict_file(cached_file, path, os_blocking);

    let mut map = registry_lock();
    let Some(LockEntry::Strict(entry)) = map.get_mut(path) else {
        unreachable!("在途获取期间，严格锁条目必须保留在注册表中");
    };
    debug_assert!(!entry.held && entry.acquiring);
    entry.acquiring = false;

    match result {
        Ok(file) => {
            entry.file = Some(file);
            entry.held = true;
            drop(map);
            Ok(FlockGuard {
                path: path.to_path_buf(),
                mode: LockMode::Exclusive,
            })
        }
        Err((maybe_file, err)) => {
            // 获取失败时推进票号并唤醒后续排队者，避免队列卡死。
            entry.serving += 1;
            if entry.waiters == 0 {
                let removed = map.remove(path);
                drop(map);
                drop(removed);
                drop(maybe_file);
            } else {
                entry.file = maybe_file;
                let notify = Arc::clone(&entry.notify);
                drop(map);
                notify.notify_all();
            }
            Err(err)
        }
    }
}

fn open_lock_file(path: &Path) -> Result<File, StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
            operation: "creating lock directory",
            path: parent.to_path_buf(),
            source,
        })?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|source| StoreError::Io {
            operation: "opening lock file",
            path: path.to_path_buf(),
            source,
        })
}

fn open_and_flock(path: &Path, mode: LockMode, blocking: Blocking) -> Result<File, StoreError> {
    let file = open_lock_file(path)?;
    flock_file(&file, path, mode, blocking)?;
    Ok(file)
}

fn acquire_strict_file(
    cached_file: Option<File>,
    path: &Path,
    blocking: Blocking,
) -> Result<File, (Option<File>, StoreError)> {
    let file = match cached_file {
        Some(file) => file,
        None => open_lock_file(path).map_err(|err| (None, err))?,
    };
    if let Err(err) = flock_file(&file, path, LockMode::Exclusive, blocking) {
        return Err((Some(file), err));
    }
    Ok(file)
}

fn flock_file(
    file: &File,
    path: &Path,
    mode: LockMode,
    blocking: Blocking,
) -> Result<(), StoreError> {
    let mut flags = match mode {
        LockMode::Shared => libc::LOCK_SH,
        LockMode::Exclusive => libc::LOCK_EX,
    };
    if blocking == Blocking::NonBlocking {
        flags |= libc::LOCK_NB;
    }
    // 调用前已释放 `REGISTRY` 互斥量；此处的阻塞等待仅针对外部进程，不会拖累其他路径的锁操作与释放。
    let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if blocking == Blocking::NonBlocking && err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(StoreError::Busy {
                path: path.to_path_buf(),
            });
        }
        return Err(StoreError::Lock {
            operation: "flock",
            path: path.to_path_buf(),
            source: err,
        });
    }
    Ok(())
}

#[cfg(test)]
struct StrictAcquirePause {
    entered: std::sync::mpsc::SyncSender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
fn strict_acquire_pauses() -> &'static Mutex<HashMap<PathBuf, StrictAcquirePause>> {
    static PAUSES: OnceLock<Mutex<HashMap<PathBuf, StrictAcquirePause>>> = OnceLock::new();
    PAUSES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn trigger_strict_acquire_pause(path: &Path) {
    let pause = strict_acquire_pauses()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    if let Some(pause) = pause {
        let _ = pause.entered.send(());
        let _ = pause.proceed.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_exclusive_acquisition_is_busy_and_releases() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("a.lock");
        let g1 = acquire_flock(&lock, LockMode::Exclusive, Blocking::Block).unwrap();
        // An independent acquisition must not be inferred as a nested hold.
        let err = acquire_flock(&lock, LockMode::Shared, Blocking::NonBlocking).unwrap_err();
        assert!(matches!(err, StoreError::Busy { .. }));
        drop(g1);
        // Fully released: shared succeeds again.
        let g3 = acquire_flock(&lock, LockMode::Shared, Blocking::NonBlocking).unwrap();
        drop(g3);
    }

    #[test]
    fn shared_nests_and_upgrade_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("b.lock");
        let g1 = acquire_flock(&lock, LockMode::Shared, Blocking::Block).unwrap();
        assert_eq!(g1.mode(), LockMode::Shared);
        let g2 = acquire_flock(&lock, LockMode::Shared, Blocking::NonBlocking).unwrap();
        assert_eq!(g2.mode(), LockMode::Shared);
        let err = acquire_flock(&lock, LockMode::Exclusive, Blocking::NonBlocking).unwrap_err();
        assert!(matches!(err, StoreError::Busy { .. }));
        drop(g2);
        drop(g1);
        let g3 = acquire_flock(&lock, LockMode::Exclusive, Blocking::NonBlocking).unwrap();
        drop(g3);
    }

    #[test]
    fn independent_same_process_exclusive_acquisition_cannot_pass() {
        let dir = tempfile::tempdir().unwrap();
        let lock = std::sync::Arc::new(dir.path().join("independent-exclusive.lock"));
        let first = acquire_flock(&lock, LockMode::Exclusive, Blocking::Block).unwrap();
        let second_lock = std::sync::Arc::clone(&lock);
        let result = std::thread::spawn(move || {
            acquire_flock(&second_lock, LockMode::Exclusive, Blocking::NonBlocking)
                .map(|_| ())
                .map_err(|err| matches!(err, StoreError::Busy { .. }))
        })
        .join()
        .unwrap();
        assert_eq!(result, Err(true));
        drop(first);
    }

    #[test]
    fn strict_lock_serializes_same_process_threads() {
        let dir = tempfile::tempdir().unwrap();
        let lock = std::sync::Arc::new(dir.path().join("strict.lock"));
        let order = std::sync::Arc::new(Mutex::new(Vec::new()));

        let g1 = acquire_flock_strict(&lock, Blocking::Block).unwrap();
        let lock2 = std::sync::Arc::clone(&lock);
        let order2 = std::sync::Arc::clone(&order);
        let t = std::thread::spawn(move || {
            // Must wait until g1 drops; nesting would let this through
            // immediately.
            let g = acquire_flock_strict(&lock2, Blocking::Block).unwrap();
            order2.lock().unwrap().push("thread");
            drop(g);
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        order.lock().unwrap().push("main");
        drop(g1);
        t.join().unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            vec!["main", "thread"],
            "strict lock must serialize same-process threads"
        );
    }

    #[test]
    fn strict_lock_serves_waiters_in_arrival_order() {
        // Barging is the failure this queue exists to prevent: with a plain
        // broadcast, whichever thread first wins the registry mutex proceeds,
        // and a writer that just released can re-take the lock ahead of peers
        // that have been waiting far longer.
        let dir = tempfile::tempdir().unwrap();
        let lock = std::sync::Arc::new(dir.path().join("fifo.lock"));
        let order = std::sync::Arc::new(Mutex::new(Vec::new()));
        let held = acquire_flock_strict(&lock, Blocking::Block).unwrap();

        let mut threads = Vec::new();
        for id in 0..8u32 {
            let lock = std::sync::Arc::clone(&lock);
            let order = std::sync::Arc::clone(&order);
            threads.push(std::thread::spawn(move || {
                let guard = acquire_flock_strict(&lock, Blocking::Block).unwrap();
                order.lock().unwrap().push(id);
                drop(guard);
            }));
            // Let this thread reach the queue before the next one arrives, so
            // arrival order is the spawn order.
            std::thread::sleep(std::time::Duration::from_millis(30));
        }

        drop(held);
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            (0..8).collect::<Vec<u32>>(),
            "strict waiters must be served in arrival order"
        );
    }

    #[test]
    fn strict_nonblocking_does_not_jump_a_queued_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let lock = std::sync::Arc::new(dir.path().join("fifo-nb.lock"));
        let held = acquire_flock_strict(&lock, Blocking::Block).unwrap();

        let waiter_lock = std::sync::Arc::clone(&lock);
        let waiter = std::thread::spawn(move || {
            let guard = acquire_flock_strict(&waiter_lock, Blocking::Block).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(guard);
        });
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Released, but the queued waiter owns the next turn.
        drop(held);
        assert!(matches!(
            acquire_flock_strict(&lock, Blocking::NonBlocking),
            Err(StoreError::Busy { .. })
        ));
        waiter.join().unwrap();

        // Queue drained: the path is fully unregistered again.
        let guard = acquire_flock_strict(&lock, Blocking::NonBlocking).unwrap();
        drop(guard);
    }

    #[test]
    fn strict_lock_nonblocking_reports_busy_same_process() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("strict-nb.lock");
        let g1 = acquire_flock_strict(&lock, Blocking::Block).unwrap();
        let err = acquire_flock_strict(&lock, Blocking::NonBlocking).unwrap_err();
        assert!(matches!(err, StoreError::Busy { .. }));
        drop(g1);
        let g2 = acquire_flock_strict(&lock, Blocking::NonBlocking).unwrap();
        drop(g2);
    }

    #[test]
    fn nesting_a_strict_lock_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("mixed.lock");
        let g1 = acquire_flock_strict(&lock, Blocking::Block).unwrap();
        let err = acquire_flock(&lock, LockMode::Exclusive, Blocking::Block).unwrap_err();
        assert!(matches!(err, StoreError::Lock { .. }));
        drop(g1);
    }

    const CHILD_LOCK_A_ENV: &str = "LATTICE_TEST_LOCK_A";
    const CHILD_LOCK_B_ENV: &str = "LATTICE_TEST_LOCK_B";
    const CHILD_EVENTS_FIFO_ENV: &str = "LATTICE_TEST_EVENTS_FIFO";
    const CHILD_STARTUP_DELAY_MS_ENV: &str = "LATTICE_TEST_CHILD_STARTUP_DELAY_MS";

    struct ExternalLocker {
        _ipc_dir: tempfile::TempDir,
        child: std::process::Child,
        stdin: Option<std::process::ChildStdin>,
        events: File,
        event_buf: Vec<u8>,
    }

    impl ExternalLocker {
        fn spawn(lock_a: &Path, lock_b: &Path) -> Self {
            Self::spawn_with_startup_delay(lock_a, lock_b, None)
        }

        fn spawn_with_startup_delay(
            lock_a: &Path,
            lock_b: &Path,
            startup_delay: Option<std::time::Duration>,
        ) -> Self {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::OpenOptionsExt;
            use std::process::{Command, Stdio};
            use std::time::Duration;

            let ipc_dir = tempfile::tempdir().expect("创建跨进程握手临时目录失败");
            let fifo_path = ipc_dir.path().join("events.fifo");
            let fifo_c =
                CString::new(fifo_path.as_os_str().as_bytes()).expect("FIFO 路径不应包含 NUL 字节");
            let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
            assert_eq!(
                rc,
                0,
                "创建跨进程握手命名管道失败：{}",
                std::io::Error::last_os_error()
            );

            // 在拉起子进程前以非阻塞方式打开读端，既避免父进程阻塞，也保证子进程随后打开写端立即成功。
            let events = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo_path)
                .expect("父进程打开握手命名管道读端失败");

            let exe = std::env::current_exe().expect("获取当前测试二进制路径失败");
            let mut command = Command::new(exe);
            command
                .arg("--exact")
                .arg("lock::tests::external_flock_child_helper")
                .arg("--ignored")
                .arg("--nocapture")
                .env(CHILD_LOCK_A_ENV, lock_a)
                .env(CHILD_LOCK_B_ENV, lock_b)
                .env(CHILD_EVENTS_FIFO_ENV, &fifo_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());
            if let Some(delay) = startup_delay {
                command.env(CHILD_STARTUP_DELAY_MS_ENV, delay.as_millis().to_string());
            }
            let mut child = command.spawn().expect("拉起跨进程持锁辅助子进程失败");
            let stdin = child.stdin.take().expect("子进程标准输入管道缺失");
            let mut locker = Self {
                _ipc_dir: ipc_dir,
                child,
                stdin: Some(stdin),
                events,
                event_buf: Vec::new(),
            };
            locker.wait_event("LOCKED_A", Duration::from_secs(5));
            locker
        }

        fn send_command(&mut self, command: &str) {
            use std::io::Write;
            let stdin = self.stdin.as_mut().expect("子进程标准输入已关闭");
            writeln!(stdin, "{command}").expect("向子进程发送同步指令失败");
            stdin.flush().expect("刷新子进程标准输入失败");
        }

        fn drain_available_events(&mut self) -> Result<bool, std::io::Error> {
            use std::io::Read;

            let mut chunk = [0u8; 256];
            loop {
                match self.events.read(&mut chunk) {
                    Ok(0) => return Ok(true),
                    Ok(n) => self.event_buf.extend_from_slice(&chunk[..n]),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        fn wait_event(&mut self, expected: &str, timeout: std::time::Duration) {
            use std::time::Instant;

            let deadline = Instant::now() + timeout;
            loop {
                if let Some(pos) = self.event_buf.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = self.event_buf.drain(..=pos).collect();
                    let line = std::str::from_utf8(&raw)
                        .expect("子进程握手事件应为合法 UTF-8")
                        .trim_end_matches(['\r', '\n']);
                    assert_eq!(
                        line, expected,
                        "子进程输出了非预期的同步事件：预期 `{expected}`，实际 `{line}`"
                    );
                    return;
                }

                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    panic!(
                        "等待子进程同步事件 `{expected}` 超时（{} 秒）",
                        timeout.as_secs_f32()
                    );
                };

                let poll_ms = remaining.as_millis().min(50) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: self.events.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    panic!("轮询子进程同步事件管道失败：{err}");
                }

                if rc > 0 {
                    let eof = self
                        .drain_available_events()
                        .expect("读取子进程同步事件管道失败");
                    if self.event_buf.contains(&b'\n') {
                        continue;
                    }
                    // Linux FIFO 在首个写端打开前不会置位 POLLHUP（此时 poll 返回 0）；
                    // 仅当写端曾经打开又全部关闭时才会观测到 POLLHUP 且 read 返回 0。
                    if eof && (pfd.revents & libc::POLLHUP != 0) {
                        if let Some(status) = self.child.try_wait().expect("查询子进程状态失败")
                        {
                            panic!("子进程在发送同步事件 `{expected}` 前提前退出：{status:?}");
                        }
                        panic!("子进程在发送同步事件 `{expected}` 前关闭了事件管道");
                    }
                }

                if let Some(status) = self.child.try_wait().expect("查询子进程状态失败") {
                    let _ = self.drain_available_events();
                    if self.event_buf.contains(&b'\n') {
                        continue;
                    }
                    panic!("子进程在发送同步事件 `{expected}` 前提前退出：{status:?}");
                }
            }
        }

        fn release_and_wait(&mut self) {
            use std::time::{Duration, Instant};

            self.send_command("RELEASE");
            self.wait_event("RELEASED", Duration::from_secs(2));
            self.stdin.take();

            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = self.child.try_wait().expect("查询子进程退出状态失败")
                {
                    assert!(status.success(), "跨进程持锁子进程异常退出：{status:?}");
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "跨进程持锁子进程在发送 RELEASED 后未在 2 秒内退出"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for ExternalLocker {
        fn drop(&mut self) {
            self.stdin.take();
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    #[test]
    #[ignore = "供跨进程文件锁隔离测试拉起独立持锁子进程"]
    fn external_flock_child_helper() {
        use std::io::{BufRead, Write};

        let Some(lock_a) = std::env::var_os(CHILD_LOCK_A_ENV) else {
            return;
        };
        let Some(events_fifo) = std::env::var_os(CHILD_EVENTS_FIFO_ENV) else {
            return;
        };
        let lock_a = PathBuf::from(lock_a);
        let lock_b = std::env::var_os(CHILD_LOCK_B_ENV).map(PathBuf::from);
        if let Some(delay_ms) = std::env::var_os(CHILD_STARTUP_DELAY_MS_ENV) {
            let ms: u64 = delay_ms
                .to_str()
                .and_then(|s| s.parse().ok())
                .expect("子进程启动延迟毫秒数格式无效");
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        let mut events = OpenOptions::new()
            .write(true)
            .open(events_fifo)
            .expect("子进程打开握手命名管道写端失败");

        let guard_a = Some(
            acquire_flock(&lock_a, LockMode::Exclusive, Blocking::Block)
                .expect("子进程独占获取锁 A 失败"),
        );
        let mut guard_b: Option<FlockGuard> = None;

        writeln!(events, "LOCKED_A").expect("子进程写出 LOCKED_A 失败");
        events.flush().expect("子进程刷新握手事件管道失败");

        let stdin = std::io::stdin().lock();
        for line in stdin.lines() {
            let Ok(command) = line else {
                break;
            };
            match command.trim() {
                "LOCK_B" => {
                    let path_b = lock_b.as_deref().expect("未传入锁 B 路径");
                    guard_b = Some(
                        acquire_flock(path_b, LockMode::Exclusive, Blocking::Block)
                            .expect("子进程独占获取锁 B 失败"),
                    );
                    writeln!(events, "LOCKED_B").expect("子进程写出 LOCKED_B 失败");
                    events.flush().expect("子进程刷新握手事件管道失败");
                }
                "RELEASE" => {
                    drop(guard_b.take());
                    drop(guard_a);
                    writeln!(events, "RELEASED").expect("子进程写出 RELEASED 失败");
                    events.flush().expect("子进程刷新握手事件管道失败");
                    return;
                }
                _ => {}
            }
        }
        drop(guard_b);
        drop(guard_a);
    }

    fn wait_for_blocked_flock(path: &Path) {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, Instant};

        let meta = std::fs::metadata(path).expect("读取锁文件元数据失败");
        let dev_ino = format!(
            "{:02x}:{:02x}:{}",
            libc::major(meta.dev()),
            libc::minor(meta.dev()),
            meta.ino()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let locks = std::fs::read_to_string("/proc/locks").expect("读取 /proc/locks 失败");
            let found = locks.lines().any(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                fields.get(1) == Some(&"->")
                    && fields.get(2) == Some(&"FLOCK")
                    && fields.get(6) == Some(&dev_ino.as_str())
            });
            if found {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "在 5 秒内未在 /proc/locks 中观测到路径 '{}'（{dev_ino}）的内核 FLOCK 阻塞等待项",
            path.display()
        );
    }

    #[derive(Clone, Copy)]
    enum CrossProcessBlockingCase {
        OperationExclusive,
        OperationShared,
        StrictInitial,
        StrictQueuedHandoff,
    }

    fn register_strict_acquire_pause(
        path: &Path,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (proceed_tx, proceed_rx) = std::sync::mpsc::sync_channel(1);
        strict_acquire_pauses()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                path.to_path_buf(),
                StrictAcquirePause {
                    entered: entered_tx,
                    proceed: proceed_rx,
                },
            );
        (entered_rx, proceed_tx)
    }

    fn wait_for_strict_waiters(path: &Path, expected: usize) {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let count = {
                let map = registry_lock();
                match map.get(path) {
                    Some(LockEntry::Strict(entry)) => entry.waiters,
                    _ => 0,
                }
            };
            if count == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "在 5 秒内未观测到严格锁 '{}' 的排队等待数达到 {expected}",
            path.display()
        );
    }

    fn wait_for_operation_waiters(path: &Path, expected: usize) {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let count = {
                let map = registry_lock();
                match map.get(path) {
                    Some(LockEntry::Operation(entry)) => entry.waiters,
                    _ => 0,
                }
            };
            if count == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "在 5 秒内未观测到操作锁 '{}' 的排队等待数达到 {expected}",
            path.display()
        );
    }

    fn run_cross_process_isolation_case(case: CrossProcessBlockingCase) {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let lock_a = dir.path().join("a.lock");
        let lock_b = dir.path().join("b.lock");
        let lock_c = dir.path().join("c.lock");
        let lock_d = dir.path().join("d.lock");
        let lock_e = dir.path().join("e.lock");

        let timeout = Duration::from_secs(2);
        let guard_b = acquire_flock(&lock_b, LockMode::Exclusive, Blocking::Block)
            .expect("父进程获取锁 B 失败");

        let (waiter_tx, waiter_rx) = mpsc::sync_channel::<Result<FlockGuard, StoreError>>(1);
        let (mut external, waiter) = match case {
            CrossProcessBlockingCase::OperationExclusive
            | CrossProcessBlockingCase::OperationShared
            | CrossProcessBlockingCase::StrictInitial => {
                let external = ExternalLocker::spawn(&lock_a, &lock_b);
                let lock_a_waiter = lock_a.clone();
                let waiter = std::thread::spawn(move || {
                    let result = match case {
                        CrossProcessBlockingCase::OperationExclusive => {
                            acquire_flock(&lock_a_waiter, LockMode::Exclusive, Blocking::Block)
                        }
                        CrossProcessBlockingCase::OperationShared => {
                            acquire_flock(&lock_a_waiter, LockMode::Shared, Blocking::Block)
                        }
                        CrossProcessBlockingCase::StrictInitial => {
                            acquire_flock_strict(&lock_a_waiter, Blocking::Block)
                        }
                        CrossProcessBlockingCase::StrictQueuedHandoff => unreachable!(),
                    };
                    let _ = waiter_tx.send(result);
                });
                (external, waiter)
            }
            CrossProcessBlockingCase::StrictQueuedHandoff => {
                let initial_guard = acquire_flock_strict(&lock_a, Blocking::Block)
                    .expect("父进程首次获取严格锁 A 失败");
                let lock_a_waiter = lock_a.clone();
                let waiter = std::thread::spawn(move || {
                    let result = acquire_flock_strict(&lock_a_waiter, Blocking::Block);
                    let _ = waiter_tx.send(result);
                });
                wait_for_strict_waiters(&lock_a, 1);

                let (entered_rx, proceed_tx) = register_strict_acquire_pause(&lock_a);
                drop(initial_guard);
                entered_rx
                    .recv_timeout(timeout)
                    .expect("排队接棒线程未在期限内到达 flock 前的同步停点");

                // 此时原持有者已释放内核锁、接棒者已领到票号并释放 REGISTRY；
                // 由外部子进程先拿到内核锁 A，再放行接棒者进入阻塞 flock。
                let external = ExternalLocker::spawn(&lock_a, &lock_b);
                proceed_tx.send(()).expect("放行接棒线程失败");
                (external, waiter)
            }
        };

        // 确认等待线程已真正阻塞在内核 flock 上，且跨进程互斥仍然生效。
        wait_for_blocked_flock(&lock_a);
        assert!(
            matches!(waiter_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "外部进程仍持有锁 A 时，当前进程等待者不应提前获锁"
        );

        let (ops_tx, ops_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let lock_a_nb = lock_a.clone();
        let lock_c_op = lock_c.clone();
        let lock_d_op = lock_d.clone();
        let lock_e_op = lock_e.clone();
        let ops_thread = std::thread::spawn(move || {
            let run = || -> Result<(), String> {
                let g_c = acquire_flock(&lock_c_op, LockMode::Exclusive, Blocking::Block)
                    .map_err(|e| format!("无关路径 C 阻塞获取失败：{e}"))?;
                drop(g_c);

                let g_d_ex = acquire_flock(&lock_d_op, LockMode::Exclusive, Blocking::NonBlocking)
                    .map_err(|e| format!("无关路径 D 非阻塞独占获取失败：{e}"))?;
                drop(g_d_ex);

                let g_d_sh = acquire_flock(&lock_d_op, LockMode::Shared, Blocking::NonBlocking)
                    .map_err(|e| format!("无关路径 D 非阻塞共享获取失败：{e}"))?;
                drop(g_d_sh);

                let g_e_nb = acquire_flock_strict(&lock_e_op, Blocking::NonBlocking)
                    .map_err(|e| format!("无关路径 E 严格非阻塞获取失败：{e}"))?;
                drop(g_e_nb);

                let g_e_blk = acquire_flock_strict(&lock_e_op, Blocking::Block)
                    .map_err(|e| format!("无关路径 E 严格阻塞获取失败：{e}"))?;
                drop(g_e_blk);

                match case {
                    CrossProcessBlockingCase::OperationExclusive => {
                        let err =
                            acquire_flock(&lock_a_nb, LockMode::Exclusive, Blocking::NonBlocking)
                                .expect_err("同路径 A 阻塞等待期间，非阻塞独占获取应返回 Busy");
                        if !matches!(err, StoreError::Busy { .. }) {
                            return Err(format!("同路径 A 非阻塞独占预期 Busy，实际：{err}"));
                        }
                    }
                    CrossProcessBlockingCase::OperationShared => {
                        let err_sh =
                            acquire_flock(&lock_a_nb, LockMode::Shared, Blocking::NonBlocking)
                                .expect_err("外部持独占锁 A 期间，非阻塞共享获取应返回 Busy");
                        if !matches!(err_sh, StoreError::Busy { .. }) {
                            return Err(format!("同路径 A 非阻塞共享预期 Busy，实际：{err_sh}"));
                        }
                        let err_ex =
                            acquire_flock(&lock_a_nb, LockMode::Exclusive, Blocking::NonBlocking)
                                .expect_err("同路径 A 阻塞等待期间，非阻塞独占获取应返回 Busy");
                        if !matches!(err_ex, StoreError::Busy { .. }) {
                            return Err(format!("同路径 A 非阻塞独占预期 Busy，实际：{err_ex}"));
                        }
                    }
                    CrossProcessBlockingCase::StrictInitial
                    | CrossProcessBlockingCase::StrictQueuedHandoff => {
                        let err = acquire_flock_strict(&lock_a_nb, Blocking::NonBlocking)
                            .expect_err("同路径 A 严格锁等待期间，非阻塞获取应返回 Busy");
                        if !matches!(err, StoreError::Busy { .. }) {
                            return Err(format!("同路径 A 严格非阻塞预期 Busy，实际：{err}"));
                        }
                    }
                }
                Ok(())
            };
            let _ = ops_tx.send(run());
        });

        match ops_rx.recv_timeout(timeout) {
            Ok(Ok(())) => {
                ops_thread.join().expect("无关路径测试线程不应 panic");
            }
            Ok(Err(msg)) => {
                drop(external);
                let _ = ops_thread.join();
                let _ = waiter.join();
                panic!("{msg}");
            }
            Err(_) => {
                drop(external);
                let _ = ops_thread.join();
                let _ = waiter.join();
                panic!("等待外部进程释放 A 期间，无关路径或非阻塞锁操作被阻塞超时");
            }
        }

        // 构造 Issue #469 描述的跨进程等待环：子进程持 A 并阻塞等待 B，父进程释放 B。
        external.send_command("LOCK_B");
        wait_for_blocked_flock(&lock_b);

        let (drop_tx, drop_rx) = mpsc::sync_channel::<()>(1);
        let drop_thread = std::thread::spawn(move || {
            drop(guard_b);
            let _ = drop_tx.send(());
        });
        if drop_rx.recv_timeout(timeout).is_err() {
            drop(external);
            let _ = drop_thread.join();
            let _ = waiter.join();
            panic!("等待外部进程释放 A 期间，释放无关路径 B 的 guard 被阻塞超时");
        }
        drop_thread.join().expect("释放 guard B 的线程不应 panic");
        external.wait_event("LOCKED_B", timeout);

        assert!(
            matches!(waiter_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "子进程获锁 B 后仍持有 A，当前进程等待者不应提前获锁 A"
        );

        external.release_and_wait();

        let guard_a = waiter_rx
            .recv_timeout(timeout)
            .expect("外部进程释放 A 后，等待者应在期限内获锁")
            .expect("外部进程释放 A 后，等待者应成功获得 FlockGuard");
        waiter.join().expect("等待线程不应 panic");
        drop(guard_a);

        // 释放完成后路径 A 应恢复干净未占用状态。
        match case {
            CrossProcessBlockingCase::OperationExclusive
            | CrossProcessBlockingCase::OperationShared => {
                let g = acquire_flock(&lock_a, LockMode::Exclusive, Blocking::NonBlocking)
                    .expect("等待者释放后应可再次非阻塞获取操作锁 A");
                drop(g);
            }
            CrossProcessBlockingCase::StrictInitial
            | CrossProcessBlockingCase::StrictQueuedHandoff => {
                let g = acquire_flock_strict(&lock_a, Blocking::NonBlocking)
                    .expect("等待者释放后应可再次非阻塞获取严格锁 A");
                drop(g);
            }
        }
    }

    #[test]
    fn cross_process_operation_exclusive_wait_does_not_block_other_paths() {
        run_cross_process_isolation_case(CrossProcessBlockingCase::OperationExclusive);
    }

    #[test]
    fn cross_process_operation_shared_wait_does_not_block_other_paths() {
        run_cross_process_isolation_case(CrossProcessBlockingCase::OperationShared);
    }

    #[test]
    fn cross_process_strict_initial_wait_does_not_block_other_paths() {
        run_cross_process_isolation_case(CrossProcessBlockingCase::StrictInitial);
    }

    #[test]
    fn cross_process_strict_queued_handoff_wait_does_not_block_other_paths() {
        run_cross_process_isolation_case(CrossProcessBlockingCase::StrictQueuedHandoff);
    }

    #[test]
    fn external_locker_waits_past_poll_slice_before_writer_opens_fifo() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let lock_a = dir.path().join("delayed-a.lock");
        let lock_b = dir.path().join("delayed-b.lock");

        // 延迟 200 ms 再打开 FIFO 写端（跨越多个 50 ms poll 切片），验证不会误判为提前退出。
        let mut external = ExternalLocker::spawn_with_startup_delay(
            &lock_a,
            &lock_b,
            Some(Duration::from_millis(200)),
        );
        let err = acquire_flock(&lock_a, LockMode::Exclusive, Blocking::NonBlocking)
            .expect_err("子进程持有锁 A 期间，非阻塞获取应返回 Busy");
        assert!(
            matches!(err, StoreError::Busy { .. }),
            "预期 StoreError::Busy，实际：{err}"
        );
        external.release_and_wait();

        let guard = acquire_flock(&lock_a, LockMode::Exclusive, Blocking::NonBlocking)
            .expect("子进程释放锁 A 后应可立即非阻塞获锁");
        drop(guard);
    }

    #[test]
    fn operation_lock_wakes_multiple_shared_waiters_then_exclusive_waiter() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let lock = Arc::new(dir.path().join("op-wakeup.lock"));
        let exclusive =
            acquire_flock(&lock, LockMode::Exclusive, Blocking::Block).expect("首次独占获取失败");

        let (acquired_tx, acquired_rx) = mpsc::sync_channel::<usize>(2);
        let (release_tx1, release_rx1) = mpsc::sync_channel::<()>(1);
        let (release_tx2, release_rx2) = mpsc::sync_channel::<()>(1);

        let spawn_shared = |id: usize, release_rx: mpsc::Receiver<()>| {
            let lock = Arc::clone(&lock);
            let acquired_tx = acquired_tx.clone();
            std::thread::spawn(move || {
                let guard = acquire_flock(&lock, LockMode::Shared, Blocking::Block)
                    .expect("阻塞共享获取应成功");
                acquired_tx.send(id).expect("通知共享获锁失败");
                let _ = release_rx.recv();
                drop(guard);
            })
        };

        let s1 = spawn_shared(1, release_rx1);
        let s2 = spawn_shared(2, release_rx2);
        wait_for_operation_waiters(&lock, 2);

        // 释放独占锁后，两个共享等待者必须能同时持锁并存。
        drop(exclusive);
        let timeout = Duration::from_secs(2);
        let mut got = vec![
            acquired_rx
                .recv_timeout(timeout)
                .expect("第一个共享等待者应在期限内获锁"),
            acquired_rx
                .recv_timeout(timeout)
                .expect("第二个共享等待者应与前者并存获锁"),
        ];
        got.sort_unstable();
        assert_eq!(got, vec![1, 2], "两个共享等待者应全部同时获锁");

        // 共享锁持有期间，新的阻塞独占获取必须等待直至全部共享锁释放。
        let (ex_tx, ex_rx) = mpsc::sync_channel::<()>(1);
        let lock_ex = Arc::clone(&lock);
        let ex_thread = std::thread::spawn(move || {
            let guard = acquire_flock(&lock_ex, LockMode::Exclusive, Blocking::Block)
                .expect("共享锁全部释放后独占获取应成功");
            let _ = ex_tx.send(());
            drop(guard);
        });
        wait_for_operation_waiters(&lock, 1);

        release_tx1.send(()).expect("放行共享持有者 1 失败");
        s1.join().expect("共享线程 1 不应 panic");
        assert!(
            matches!(ex_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "仍有第二个共享持有者时，独占等待者不得提前获锁"
        );

        release_tx2.send(()).expect("放行共享持有者 2 失败");
        s2.join().expect("共享线程 2 不应 panic");
        ex_rx
            .recv_timeout(timeout)
            .expect("全部共享锁释放后，独占等待者应在期限内获锁");
        ex_thread.join().expect("独占线程不应 panic");
    }

    #[test]
    fn open_failure_cleans_up_registry_and_does_not_strand_strict_queue() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").expect("创建占位普通文件失败");

        // 1. 操作锁（独占与共享）打开失败后，不得在注册表残留僵死条目。
        let op_lock = blocker.join("op.lock");
        assert!(
            matches!(
                acquire_flock(&op_lock, LockMode::Exclusive, Blocking::Block),
                Err(StoreError::Io { .. })
            ),
            "父路径为普通文件时，操作独占锁应返回 Io 错误"
        );
        assert!(
            matches!(
                acquire_flock(&op_lock, LockMode::Shared, Blocking::Block),
                Err(StoreError::Io { .. })
            ),
            "父路径为普通文件时，操作共享锁应返回 Io 错误"
        );

        // 2. 严格锁首个获取打开失败时，必须推进票号唤醒后续排队者并清理条目。
        let strict_lock = blocker.join("strict.lock");
        let (entered_rx, proceed_tx) = register_strict_acquire_pause(&strict_lock);
        let timeout = Duration::from_secs(2);

        let first_path = strict_lock.clone();
        let first = std::thread::spawn(move || acquire_flock_strict(&first_path, Blocking::Block));
        entered_rx
            .recv_timeout(timeout)
            .expect("首个严格锁获取未到达打开前停点");

        let (second_tx, second_rx) = mpsc::sync_channel::<Result<FlockGuard, StoreError>>(1);
        let second_path = strict_lock.clone();
        let second = std::thread::spawn(move || {
            let _ = second_tx.send(acquire_flock_strict(&second_path, Blocking::Block));
        });
        wait_for_strict_waiters(&strict_lock, 1);

        proceed_tx.send(()).expect("放行首个严格锁获取失败");
        assert!(
            matches!(
                first.join().expect("首个严格锁线程不应 panic"),
                Err(StoreError::Io { .. })
            ),
            "首个严格锁获取应因父路径为普通文件返回 Io 错误"
        );
        let second_res = second_rx
            .recv_timeout(timeout)
            .expect("首个严格锁打开失败后，后续排队者应被唤醒而不能卡死");
        second.join().expect("第二个严格锁线程不应 panic");
        assert!(
            matches!(second_res, Err(StoreError::Io { .. })),
            "第二个严格锁获取同样应返回 Io 错误，实际：{second_res:?}"
        );

        // 移除占位文件后，两个路径均应恢复可正常获取，证明注册表中无僵死残留。
        std::fs::remove_file(&blocker).expect("删除占位普通文件失败");
        let g_op = acquire_flock(&op_lock, LockMode::Exclusive, Blocking::NonBlocking)
            .expect("移除故障原因后，操作锁应恢复可用");
        drop(g_op);
        let g_strict = acquire_flock_strict(&strict_lock, Blocking::NonBlocking)
            .expect("移除故障原因后，严格锁应恢复可用");
        drop(g_strict);
    }

    #[test]
    fn strict_lock_over_operation_lock_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("mixed-reverse.lock");
        let g1 =
            acquire_flock(&lock, LockMode::Exclusive, Blocking::Block).expect("获取操作锁失败");
        let err = acquire_flock_strict(&lock, Blocking::NonBlocking)
            .expect_err("在操作锁路径上混用严格锁应报错");
        assert!(
            matches!(err, StoreError::Lock { .. }),
            "混用严格锁预期返回 StoreError::Lock，实际：{err}"
        );
        drop(g1);
    }
}
