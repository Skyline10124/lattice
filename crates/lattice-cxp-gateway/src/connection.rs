// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use crate::GatewayError;
use lattice_cxp::{
    CXP_VERSION, DescribeOk, Frame, FrameError, NodeName, Request, Response, decode_frame_body,
    decode_frame_len, write_frame,
};
use lattice_store::{ProtectedKind, check_protected};
use rustix::net::{RecvFlags, recv, sockopt::socket_peercred};
use std::{
    collections::BTreeSet,
    io::{self, ErrorKind},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::{Instant, timeout_at},
};

pub(crate) struct Endpoint {
    pub name: NodeName,
    pub path: PathBuf,
    pub uid: u32,
}

pub(crate) async fn step<T>(
    name: &NodeName,
    deadline: Instant,
    label: &str,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, GatewayError> {
    let node = name.as_str();
    let expired = || GatewayError(format!("CXP 节点 `{node}` 在{label}时到达期限"));
    if Instant::now() >= deadline {
        return Err(expired());
    }
    let result = timeout_at(deadline, work).await.map_err(|_| expired())?;
    if Instant::now() >= deadline {
        return Err(expired());
    }
    result.map_err(|reason| GatewayError(format!("CXP 节点 `{node}` 在{label}时{reason}")))
}

impl Endpoint {
    pub async fn connect(
        &self,
        deadline: Instant,
    ) -> Result<(Connection, String, Duration), GatewayError> {
        let path = self.path.clone();
        let uid = self.uid;
        step(&self.name, deadline, "核对目录与套接字", async {
            tokio::task::spawn_blocking(move || {
                let dir = path.parent().expect("套接字路径包含 nodes 目录");
                for (p, kind) in [
                    (dir, ProtectedKind::Directory),
                    (path.as_path(), ProtectedKind::Socket),
                ] {
                    check_protected(p, kind, uid)
                        .map_err(|e| format!("检查 {} 失败：{e}", p.display()))?;
                }
                Ok(())
            })
            .await
            .map_err(|e| format!("检查任务失败：{e}"))?
        })
        .await?;
        let stream = step(&self.name, deadline, "连接", async {
            UnixStream::connect(&self.path)
                .await
                .map_err(|e| format!("无法连接 {}：{e}", self.path.display()))
        })
        .await?;
        step(&self.name, deadline, "核对对端 UID", async {
            check_peer_uid(&stream, uid)
        })
        .await?;
        let mut conn = Connection {
            stream,
            last_id: 0,
            reader: Reader::default(),
            pending_cancels: BTreeSet::new(),
        };
        let (id, grace) = step(&self.name, deadline, "握手", conn.hello()).await?;
        Ok((conn, id, grace))
    }
}

fn check_peer_uid(stream: &UnixStream, expected_uid: u32) -> Result<(), String> {
    let actual = socket_peercred(stream)
        .map_err(|e| format!("无法读取 SO_PEERCRED：{e}"))?
        .uid
        .as_raw();
    if actual != expected_uid {
        return Err(format!("发现对端 UID 为 {actual}，应为 {expected_uid}"));
    }
    Ok(())
}

pub(crate) struct Connection {
    stream: UnixStream,
    last_id: u64,
    reader: Reader,
    // execute 可以先于 cancel_ok 结算，迟到的确认仍按连接内的编号核对。
    pending_cancels: BTreeSet<u64>,
}

pub(crate) struct EncodedRequest {
    request_id: u64,
    cancel: bool,
    bytes: Vec<u8>,
}

impl Connection {
    pub fn alive(&self) -> bool {
        match recv(
            &self.stream,
            &mut [0u8; 1],
            RecvFlags::PEEK | RecvFlags::DONTWAIT,
        ) {
            Ok((_, len)) => len != 0,
            Err(e) => e == rustix::io::Errno::AGAIN,
        }
    }

    pub fn encode(&self, message: Request) -> Result<EncodedRequest, FrameError> {
        let request_id = self.last_id + 1;
        let cancel = matches!(message, Request::Cancel { .. });
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Frame {
                request_id,
                message,
            },
        )?;
        Ok(EncodedRequest {
            request_id,
            cancel,
            bytes,
        })
    }

    pub async fn send(&mut self, request: EncodedRequest) -> Result<u64, ExchangeError> {
        self.stream
            .write_all(&request.bytes)
            .await
            .map_err(ExchangeError::Io)?;
        self.last_id = request.request_id;
        if request.cancel {
            self.pending_cancels.insert(request.request_id);
        }
        Ok(request.request_id)
    }

    pub async fn receive(&mut self, id: u64) -> Result<Response, ExchangeError> {
        loop {
            let frame = self.reader.read(&mut self.stream).await?;
            if frame.message == Response::CancelOk && self.pending_cancels.remove(&frame.request_id)
            {
                continue;
            }
            if frame.request_id != id {
                return Err(ExchangeError::WrongId(frame.request_id));
            }
            return Ok(frame.message);
        }
    }

    pub async fn exchange(&mut self, message: Request) -> Result<Response, ExchangeError> {
        let id = self.send(self.encode(message)?).await?;
        self.receive(id).await
    }

    async fn hello(&mut self) -> Result<(String, Duration), String> {
        let reply = self
            .exchange(Request::Hello {
                supported_versions: vec![CXP_VERSION],
            })
            .await
            .map_err(|e| match e {
                ExchangeError::Io(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::UnexpectedEof
                            | ErrorKind::ConnectionReset
                            | ErrorKind::BrokenPipe
                    ) =>
                {
                    "关闭了连接".into()
                }
                other => other.reason(),
            })?;
        match reply {
            Response::HelloOk {
                version,
                node_id,
                capabilities,
            } if version == CXP_VERSION => {
                Ok((node_id, Duration::from_millis(capabilities.settle_grace_ms)))
            }
            Response::HelloOk { version, .. } => {
                Err(format!("返回版本 {version}，本端版本为 {CXP_VERSION}"))
            }
            Response::HelloUnsupported { supported_versions } => {
                let versions: Vec<_> = supported_versions.into_iter().map(|v| v.as_u32()).collect();
                Err(format!(
                    "不支持本端版本 {CXP_VERSION}，节点支持的版本为 {versions:?}"
                ))
            }
            _ => Err("返回了意外的握手回复".into()),
        }
    }

    pub async fn describe(&mut self) -> Result<DescribeOk, String> {
        match self
            .exchange(Request::Describe)
            .await
            .map_err(ExchangeError::reason)?
        {
            Response::DescribeOk(description) => Ok(description),
            _ => Err("返回了意外的目录回复".into()),
        }
    }
}

pub(crate) enum ExchangeError {
    Timeout,
    Io(io::Error),
    Protocol(FrameError),
    WrongId(u64),
}

impl ExchangeError {
    fn reason(self) -> String {
        match self {
            Self::Timeout => "等待回复超时".into(),
            Self::Io(e) => format!("连接读写失败：{e}"),
            Self::Protocol(e) => format!("帧错误：{e}"),
            Self::WrongId(id) => format!("返回了意外的 request_id {id}"),
        }
    }
}

impl From<FrameError> for ExchangeError {
    fn from(e: FrameError) -> Self {
        match e {
            FrameError::Io(e) => Self::Io(e),
            other => Self::Protocol(other),
        }
    }
}

// 轮询取消会打断读操作。每次 read 返回后先保存进度，再让出执行权。
#[derive(Default)]
struct Reader {
    prefix: [u8; 4],
    prefix_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl Reader {
    async fn read(&mut self, stream: &mut UnixStream) -> Result<Frame<Response>, FrameError> {
        fill(stream, &mut self.prefix, &mut self.prefix_read).await?;
        if self.body.is_empty() {
            self.body.resize(decode_frame_len(self.prefix)?, 0);
        }
        fill(stream, &mut self.body, &mut self.body_read).await?;
        let frame = decode_frame_body(&self.body)?;
        *self = Self::default();
        Ok(frame)
    }
}

async fn fill(
    stream: &mut UnixStream,
    buf: &mut [u8],
    offset: &mut usize,
) -> Result<(), FrameError> {
    while *offset < buf.len() {
        let n = stream
            .read(&mut buf[*offset..])
            .await
            .map_err(FrameError::Io)?;
        if n == 0 {
            return Err(FrameError::Io(ErrorKind::UnexpectedEof.into()));
        }
        *offset += n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_uid_must_match() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        check_peer_uid(&stream, uid).unwrap();
        assert!(check_peer_uid(&stream, uid + 1).is_err());
    }
}
