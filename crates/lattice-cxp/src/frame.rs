// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 字节流帧编解码与有界序列化辅助。

use std::fmt;
use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// 单帧 JSON 负载最大字节数（8 MiB，不含 4 字节大端长度前缀）。
pub(crate) const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const _: () = assert!(MAX_FRAME_BYTES <= u32::MAX as usize);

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
    /// 帧负载解码失败，包括 JSON 语法、字段类型和协议值校验错误。
    Decode(serde_json::Error),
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
            Self::Decode(err) => write!(f, "帧负载解码失败：{err}"),
            Self::Serialize(err) => write!(f, "帧负载 JSON 序列化失败：{err}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::Decode(err) | Self::Serialize(err) => Some(err),
            Self::TruncatedPrefix { .. }
            | Self::TruncatedPayload { .. }
            | Self::EmptyFrame
            | Self::FrameTooLarge { .. } => None,
        }
    }
}

/// 计长时写入 io::sink()，编码时写入帧缓冲区。两者在同一处限制负载大小。
struct BoundedWriter<W> {
    inner: W,
    remaining: usize,
    exceeded: bool,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.remaining {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "序列化输出超过字节上限",
            ));
        }
        let written = self.inner.write(buf)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// 返回紧凑 JSON 的字节数，超限时提前中止并返回 Ok(None)。
fn write_json_within<W: Write, T: Serialize>(
    inner: W,
    value: &T,
    limit: usize,
) -> Result<Option<usize>, serde_json::Error> {
    let mut writer = BoundedWriter {
        inner,
        remaining: limit,
        exceeded: false,
    };
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(Some(limit - writer.remaining)),
        Err(_) if writer.exceeded => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn json_len_within<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<Option<usize>, serde_json::Error> {
    write_json_within(io::sink(), value, limit)
}

/// 从字节流读取并解码一帧；在帧边界遇到正常 EOF 时返回 `Ok(None)`。
pub fn read_frame<R: Read, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<Frame<T>>, FrameError> {
    read_payload(reader, decode_frame_body)
}

pub(super) fn read_payload<R: Read, T>(
    reader: &mut R,
    decode: impl FnOnce(&[u8]) -> Result<T, FrameError>,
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

    let length = decode_frame_len(prefix)?;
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

    decode(&payload).map(Some)
}

/// 在分配正文之前检查长度前缀。
pub fn decode_frame_len(prefix: [u8; 4]) -> Result<usize, FrameError> {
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

    Ok(length)
}

/// 解码已经按长度前缀收齐的正文。
pub fn decode_frame_body<T: DeserializeOwned>(payload: &[u8]) -> Result<Frame<T>, FrameError> {
    decode_payload(payload)
}

// 脚本管道与 CXP 帧共用 JSON 解码，管道消息没有请求编号。
pub(super) fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, FrameError> {
    let text = std::str::from_utf8(payload).map_err(FrameError::InvalidUtf8)?;
    serde_json::from_str(text).map_err(FrameError::Decode)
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
    // 预留长度前缀，完整编码并确认未超限后才向外写出。
    let mut buffer = vec![0; 4];
    let len = write_json_within(&mut buffer, frame, MAX_FRAME_BYTES)
        .map_err(FrameError::Serialize)?
        .ok_or(FrameError::FrameTooLarge {
            length: None,
            max: MAX_FRAME_BYTES,
        })?;
    buffer[..4].copy_from_slice(&(len as u32).to_be_bytes());
    writer.write_all(&buffer).map_err(FrameError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_separate_prefix_and_body() {
        assert!(matches!(
            decode_frame_len([0; 4]),
            Err(FrameError::EmptyFrame)
        ));
        assert!(matches!(
            decode_frame_len(8_388_609_u32.to_be_bytes()),
            Err(FrameError::FrameTooLarge { .. })
        ));
        let frame = Frame {
            request_id: 1,
            message: 42,
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).unwrap();
        assert_eq!(decode_frame_body::<i32>(&bytes[4..]).unwrap(), frame);
    }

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
    fn decode_covers_json_syntax_field_types_and_protocol_validation() {
        for payload in [
            r#"{"request_id":1,"message":}"#,
            r#"{"request_id":1,"message":42}"#,
            r#"{"request_id":1,"message":"short"}"#,
        ] {
            let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(payload.as_bytes());
            let err = read_frame::<_, crate::CatalogDigest>(&mut bytes.as_slice()).unwrap_err();
            assert!(matches!(err, FrameError::Decode(_)), "{err}");
        }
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
    fn invalid_path_encoding_is_a_serialization_error_before_any_write() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

        let frame = Frame {
            request_id: 1,
            message: Path::new(OsStr::from_bytes(b"/\xff")),
        };
        assert!(json_len_within(&frame, MAX_FRAME_BYTES).is_err());
        let mut bytes = Vec::new();
        assert!(matches!(
            write_frame(&mut bytes, &frame),
            Err(FrameError::Serialize(_))
        ));
        assert!(bytes.is_empty());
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
