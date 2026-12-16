// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 只计存活分配请求的字节数，底层分配失败时撤销预留。

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const LIMIT: usize = 134_217_728;

struct Budget(AtomicUsize);

impl Budget {
    fn reserve(&self, old: usize, new: usize) -> bool {
        let growth = new.saturating_sub(old);
        growth == 0
            || self
                .0
                .fetch_update(Relaxed, Relaxed, |live| {
                    live.checked_add(growth).filter(|&n| n <= LIMIT)
                })
                .is_ok()
    }

    fn release(&self, old: usize, new: usize) {
        if old > new {
            self.0.fetch_sub(old - new, Relaxed);
        }
    }
}

#[cfg(not(test))]
mod system {
    use super::*;
    use lattice_cxp::act::MEMORY_LIMIT_EXIT_CODE;
    use std::alloc::{GlobalAlloc, Layout, System};

    #[global_allocator]
    static ALLOCATOR: Budget = Budget(AtomicUsize::new(0));

    fn exceeded() -> ! {
        let message = "lattice-act: 超出内存上限 134217728 字节\n".as_bytes();
        // 分配器内不能再分配，直接写静态字节串并跳过退出清理。
        unsafe {
            while libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len()) == -1
                && *libc::__errno_location() == libc::EINTR
            {}
            libc::_exit(MEMORY_LIMIT_EXIT_CODE)
        }
    }

    impl Budget {
        fn allocate(&self, old: usize, new: usize, allocate: impl FnOnce() -> *mut u8) -> *mut u8 {
            if !self.reserve(old, new) {
                exceeded()
            }
            let ptr = allocate();
            if ptr.is_null() {
                self.release(new, old);
            } else {
                self.release(old, new);
            }
            ptr
        }
    }

    // 原样转交调用方保证有效的指针与布局，不改动分配结果。
    unsafe impl GlobalAlloc for Budget {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            self.allocate(0, layout.size(), || unsafe { System.alloc(layout) })
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            self.allocate(0, layout.size(), || unsafe { System.alloc_zeroed(layout) })
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
            self.release(layout.size(), 0);
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
            self.allocate(layout.size(), new, || unsafe {
                System.realloc(ptr, layout, new)
            })
        }
    }
}

#[test]
fn counts_live_bytes() {
    let budget = Budget(AtomicUsize::new(0));
    assert!(budget.reserve(0, 100));
    assert!(budget.reserve(100, LIMIT));
    assert!(!budget.reserve(0, 1));
    assert_eq!(budget.0.load(Relaxed), LIMIT);
    budget.release(LIMIT, 50);
    assert_eq!(budget.0.load(Relaxed), 50);
}
