// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 受保护路径核对和普通文本文件的限量读取。

use std::{
    fmt, fs,
    io::{self, Read},
    num::NonZeroU32,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectedKind {
    Directory,
    RegularFile,
    Socket,
}

impl fmt::Display for ProtectedKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Directory => "目录",
            Self::RegularFile => "普通文件",
            Self::Socket => "套接字",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProtectionError {
    #[error("无法检查路径：{0}")]
    Inspect(#[source] io::Error),
    #[error("路径最后一段是符号链接")]
    Symlink,
    #[error("属主 UID 为 {actual_uid}，应为 {expected_uid}")]
    WrongOwner { actual_uid: u32, expected_uid: u32 },
    #[error("路径类型应为{expected}")]
    WrongType { expected: ProtectedKind },
    #[error("同组或其他用户可写（权限 {mode:04o}）")]
    GroupOrOtherWritable { mode: u32 },
}

/// 只检查最后一段。套接字只核对属主与类型，所在目录由调用方另行核对。
pub fn check_protected(
    path: &Path,
    kind: ProtectedKind,
    expected_uid: u32,
) -> Result<(), ProtectionError> {
    let meta = fs::symlink_metadata(path).map_err(ProtectionError::Inspect)?;
    if meta.is_symlink() {
        return Err(ProtectionError::Symlink);
    }
    if meta.uid() != expected_uid {
        return Err(ProtectionError::WrongOwner {
            actual_uid: meta.uid(),
            expected_uid,
        });
    }
    let matches = match kind {
        ProtectedKind::Directory => meta.is_dir(),
        ProtectedKind::RegularFile => meta.is_file(),
        ProtectedKind::Socket => meta.file_type().is_socket(),
    };
    if !matches {
        return Err(ProtectionError::WrongType { expected: kind });
    }
    let mode = meta.mode() & 0o7777;
    if kind != ProtectedKind::Socket && mode & 0o022 != 0 {
        return Err(ProtectionError::GroupOrOtherWritable { mode });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ReadRegularFileError {
    #[error("不是普通文件")]
    NotRegularFile,
    #[error("文件超过 {max_bytes} 字节")]
    TooLarge { max_bytes: usize },
    #[error("文件不是有效的 UTF-8：{0}")]
    InvalidUtf8(#[source] std::str::Utf8Error),
    #[error("读取文件失败：{0}")]
    Io(#[from] io::Error),
}

pub fn read_regular_file(path: &Path, max_bytes: usize) -> Result<String, ReadRegularFileError> {
    if !fs::metadata(path)?.is_file() {
        return Err(ReadRegularFileError::NotRegularFile);
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(ReadRegularFileError::TooLarge { max_bytes });
    }
    String::from_utf8(bytes).map_err(|error| ReadRegularFileError::InvalidUtf8(error.utf8_error()))
}

/// 字节偏移所在的行号，从 1 开始。
pub fn byte_offset_line(content: &str, byte_offset: usize) -> NonZeroU32 {
    let newlines = content
        .bytes()
        .take(byte_offset)
        .filter(|&byte| byte == b'\n')
        .count();
    NonZeroU32::MIN.saturating_add(u32::try_from(newlines).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_file_read_accepts_limit_and_rejects_one_extra_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bounded.txt");
        std::fs::write(&path, "12345678").unwrap();
        assert_eq!(read_regular_file(&path, 8).unwrap(), "12345678");
        std::fs::write(&path, "123456789").unwrap();
        let error = read_regular_file(&path, 8).unwrap_err();
        assert!(matches!(
            error,
            ReadRegularFileError::TooLarge { max_bytes: 8 }
        ));
        assert_eq!(error.to_string(), "文件超过 8 字节");
    }

    #[test]
    fn fifo_is_rejected_before_opening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RWXU).unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = send.send(read_regular_file(&path, 8));
        });
        // 超时即失败；不 join 阻塞的线程，测试进程不会等待它退出。
        let result = recv
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("FIFO 必须在 open 前被拒绝");
        worker.join().unwrap();
        let error = result.unwrap_err();
        assert!(matches!(error, ReadRegularFileError::NotRegularFile));
        assert_eq!(error.to_string(), "不是普通文件");
    }
}
