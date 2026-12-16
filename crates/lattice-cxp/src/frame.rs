// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 字节流帧编解码与有界序列化辅助。

use std::fmt;
use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// 单帧 JSON 负载最大字节数（8 MiB，不含 4 字节大端长度前缀）。
pub(crate) const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// 协议帧：连接内唯一的 `request_id` 与消息体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame<T> {
    pub request_id: u64,
    pub message: T,
}

/// 帧编解码错误。
#[derive(Debug)]
pub enum FrameError {
    /// 底层 I/O 错误。
    Io(io::Error),
    /// 长度前缀未读满 4 字节即遇到 EOF。
    TruncatedPrefix { bytes_read: usize },
    /// 负载未按声明长度读完即遇到 EOF。
    TruncatedPayload { expected: usize, actual: usize },
    /// 帧长度为 0，无法承载有效的 JSON 负载。
    EmptyFrame,
    /// 帧负载超过单帧上限。
    ///
    /// 解码时为前缀声明的字节数；编码时为避免构建超大缓冲区而在超限处即刻中止，故为 `None`。
    FrameTooLarge { length: Option<usize>, max: usize },
    /// 帧负载不是有效的 UTF-8 字节序列。
    InvalidUtf8(std::str::Utf8Error),
    /// 帧负载不是合法的协议 JSON。
    InvalidJson(serde_json::Error),
    /// 序列化消息时出错。
    Serialize(serde_json::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "帧读写 I/O 错误：{err}"),
            Self::TruncatedPrefix { bytes_read } => {
                write!(f, "帧长度前缀被截断：仅读取 {bytes_read} 字节，期望 4 字节")
            }
            Self::TruncatedPayload { expected, actual } => {
                write!(
                    f,
                    "帧负载被截断：仅读取 {actual} 字节，期望 {expected} 字节"
                )
            }
            Self::EmptyFrame => write!(f, "帧长度为 0，缺少 JSON 负载"),
            Self::FrameTooLarge {
                length: Some(length),
                max,
            } => write!(f, "帧负载长度 {length} 字节超过单帧上限 {max} 字节"),
            Self::FrameTooLarge { length: None, max } => {
                write!(f, "待编码的帧负载超过单帧上限 {max} 字节")
            }
            Self::InvalidUtf8(err) => write!(f, "帧负载不是有效 UTF-8：{err}"),
            Self::InvalidJson(err) => write!(f, "帧负载 JSON 解析失败：{err}"),
            Self::Serialize(err) => write!(f, "帧负载 JSON 序列化失败：{err}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::InvalidJson(err) | Self::Serialize(err) => Some(err),
            Self::TruncatedPrefix { .. }
            | Self::TruncatedPayload { .. }
            | Self::EmptyFrame
            | Self::FrameTooLarge { .. } => None,
        }
    }
}

/// 仅统计紧凑 JSON 字节数而不分配输出缓冲区的有界计数器；超出 `limit` 即中止写入。
struct BoundedCounter {
    count: usize,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.count) {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "序列化输出超过字节上限",
            ));
        }
        self.count += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 测量紧凑 JSON 序列化长度；超过 `limit` 时提前中止并返回 `Ok(None)`。
pub(crate) fn json_len_within<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<Option<usize>, serde_json::Error> {
    let mut counter = BoundedCounter {
        count: 0,
        limit,
        exceeded: false,
    };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => Ok(Some(counter.count)),
        Err(_) if counter.exceeded => Ok(None),
        Err(err) => Err(err),
    }
}

/// 在 `MAX_FRAME_BYTES` 内缓冲编码帧，避免对超大输入先分配任意大小的字节数组。
struct BoundedFrameBuffer {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedFrameBuffer {
    fn new(limit: usize) -> Self {
        // 头部 4 字节留作大端长度前缀，写入前直接回填。
        Self {
            buf: vec![0u8; 4],
            limit,
            exceeded: false,
        }
    }

    fn payload_len(&self) -> usize {
        self.buf.len() - 4
    }
}

impl Write for BoundedFrameBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let current = self.payload_len();
        if data.len() > self.limit.saturating_sub(current) {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "帧负载超过单帧上限",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 从字节流读取并解码一帧；在帧边界遇到正常 EOF 时返回 `Ok(None)`。
pub fn read_frame<R: Read, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<Frame<T>>, FrameError> {
    read_payload(reader)
}

pub(super) fn read_payload<R: Read, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, FrameError> {
    let mut prefix = [0u8; 4];
    let mut prefix_read = 0;
    while prefix_read < 4 {
        match reader.read(&mut prefix[prefix_read..]) {
            Ok(0) => {
                if prefix_read == 0 {
                    return Ok(None);
                }
                return Err(FrameError::TruncatedPrefix {
                    bytes_read: prefix_read,
                });
            }
            Ok(n) => prefix_read += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    let length = u32::from_be_bytes(prefix) as usize;
    // 必须先判断单帧上限，再分配和读取正文，防止恶意前缀耗尽内存。
    if length > MAX_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge {
            length: Some(length),
            max: MAX_FRAME_BYTES,
        });
    }
    if length == 0 {
        return Err(FrameError::EmptyFrame);
    }

    let mut payload = vec![0u8; length];
    let mut offset = 0;
    while offset < length {
        match reader.read(&mut payload[offset..]) {
            Ok(0) => {
                return Err(FrameError::TruncatedPayload {
                    expected: length,
                    actual: offset,
                });
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    let text = std::str::from_utf8(&payload).map_err(FrameError::InvalidUtf8)?;
    let frame = serde_json::from_str::<T>(text).map_err(FrameError::InvalidJson)?;
    Ok(Some(frame))
}

/// 将一帧编码并写入字节流，负载超过单帧上限时拒绝且不写出任何字节。
pub fn write_frame<W: Write, T: Serialize>(
    writer: &mut W,
    frame: &Frame<T>,
) -> Result<(), FrameError> {
    write_payload(writer, frame)
}

pub(super) fn write_payload<W: Write, T: Serialize>(
    writer: &mut W,
    frame: &T,
) -> Result<(), FrameError> {
    let mut buffer = BoundedFrameBuffer::new(MAX_FRAME_BYTES);
    if let Err(err) = serde_json::to_writer(&mut buffer, frame) {
        if buffer.exceeded {
            return Err(FrameError::FrameTooLarge {
                length: None,
                max: MAX_FRAME_BYTES,
            });
        }
        return Err(FrameError::Serialize(err));
    }

    let payload_len = buffer.payload_len();
    if payload_len == 0 {
        return Err(FrameError::EmptyFrame);
    }
    let len_u32 = u32::try_from(payload_len).map_err(|_| FrameError::FrameTooLarge {
        length: Some(payload_len),
        max: MAX_FRAME_BYTES,
    })?;
    buffer.buf[0..4].copy_from_slice(&len_u32.to_be_bytes());
    writer.write_all(&buffer.buf).map_err(FrameError::Io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_endian_prefix_and_clean_eof_at_frame_boundary() {
        let frame = Frame {
            request_id: 7,
            message: "中文".to_owned(),
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &frame).unwrap();
        let payload = r#"{"request_id":7,"message":"中文"}"#.as_bytes();
        assert_eq!(&wire[..4], &(payload.len() as u32).to_be_bytes());
        assert_eq!(&wire[4..], payload);
        let mut reader = wire.as_slice();
        assert_eq!(read_frame(&mut reader).unwrap(), Some(frame));
        assert_eq!(read_frame::<_, String>(&mut reader).unwrap(), None);
    }

    #[test]
    fn payload_limit_checked_before_writing_or_reading_body() {
        let mut frame = Frame {
            request_id: 1,
            message: String::new(),
        };
        let limit = 8 * 1024 * 1024;
        frame.message = "x".repeat(limit - serde_json::to_vec(&frame).unwrap().len());
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(bytes.len(), limit + 4);
        assert_eq!(
            read_frame::<_, String>(&mut bytes.as_slice())
                .unwrap()
                .as_ref(),
            Some(&frame)
        );

        frame.message.push('x');
        bytes.clear();
        assert!(matches!(
            write_frame(&mut bytes, &frame),
            Err(FrameError::FrameTooLarge { .. })
        ));
        assert!(bytes.is_empty());

        bytes.extend_from_slice(&(limit as u32 + 1).to_be_bytes());
        bytes.extend_from_slice(b"body");
        let mut reader = bytes.as_slice();
        assert!(matches!(
            read_frame::<_, String>(&mut reader),
            Err(FrameError::FrameTooLarge { .. })
        ));
        assert_eq!(reader, b"body");
    }

    #[test]
    fn eof_during_prefix_or_payload_is_an_error() {
        assert!(matches!(
            read_frame::<_, String>(&mut &[0, 0][..]),
            Err(FrameError::TruncatedPrefix { bytes_read: 2 })
        ));
        assert!(matches!(
            read_frame::<_, String>(&mut &[0, 0, 0, 5, b'{'][..]),
            Err(FrameError::TruncatedPayload {
                expected: 5,
                actual: 1
            })
        ));
    }
}
