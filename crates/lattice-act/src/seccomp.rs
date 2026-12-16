// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 在读取第一帧前收紧进程可用的系统调用。

use libc::{sock_filter, sock_fprog};
use std::io;

const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const ALLOWED: &[libc::c_long] = &[
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_brk,
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_exit_group,
    libc::SYS_sigaltstack,
    libc::SYS_rt_sigprocmask,
    libc::SYS_clock_gettime,
    libc::SYS_getrandom,
];

fn instruction(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter {
        code: code as u16,
        k,
        jt,
        jf,
    }
}

pub(super) fn install() -> io::Result<()> {
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;
    // seccomp_data 的 nr 在偏移 0，arch 在偏移 4，均为 32 位。
    let kill = instruction(RETURN, libc::SECCOMP_RET_KILL_PROCESS, 0, 0);
    let mut filter = [kill; 5 + 2 * ALLOWED.len()];
    filter[0] = instruction(LOAD, 4, 0, 0);
    filter[1] = instruction(EQUAL, AUDIT_ARCH_X86_64, 1, 0);
    filter[3] = instruction(LOAD, 0, 0, 0);
    for (pair, &nr) in filter[4..].chunks_exact_mut(2).zip(ALLOWED) {
        pair[0] = instruction(EQUAL, nr as u32, 0, 1);
        pair[1] = instruction(RETURN, libc::SECCOMP_RET_ALLOW, 0, 0);
    }
    let prog = sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // 内核在调用期间复制程序，栈上数组在返回前始终有效。
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, 0, &prog) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[test]
fn denies_openat() {
    // 子进程只装过滤器、发起系统调用和直接退出，避免触碰其他线程遗留的锁。
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            if install().is_err() {
                libc::_exit(1)
            }
            libc::syscall(
                libc::SYS_openat,
                libc::AT_FDCWD,
                c"/".as_ptr(),
                libc::O_RDONLY,
                0,
            );
            libc::_exit(2);
        }
        assert!(pid > 0, "创建子进程失败");
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGSYS);
    }
}
