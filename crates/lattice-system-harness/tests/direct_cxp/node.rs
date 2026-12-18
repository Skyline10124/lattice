// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 只用线格式与后台通信。测试通过请求队列观察分发与取消的时机。

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::mpsc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    runtime::Runtime,
};

pub const DIGEST: &str = "86c3ba42cc37fdd1df2e9dd4cd93d5deff08cf4e455435770d3d12e1c4ff72f2";
pub const ID: &str = "9a200d82-17be-4519-a35c-57cf2944fa6c";

#[derive(Clone, Copy, Debug)]
pub enum Behavior {
    Version,
    Overlap,
    Skills,
    Silent,
    Success,
    AwaitCancel,
    Deadline,
    Disconnect,
    Expired,
    HoldSecond,
}

pub struct Node {
    _runtime: Runtime,
    pub requests: mpsc::Receiver<Value>,
}

impl Node {
    pub fn start(home: &Path, behavior: Behavior) -> Self {
        let root = fs::canonicalize(home.join(".lattice")).unwrap();
        let nodes = root.join("nodes");
        fs::DirBuilder::new().mode(0o700).create(&nodes).unwrap();
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(root.join("nodes.toml"))
            .unwrap()
            .write_all(b"default=['notes']\n")
            .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _guard = runtime.enter();
            UnixListener::bind(nodes.join("notes.sock")).unwrap()
        };
        let (tx, requests) = mpsc::channel();
        runtime.spawn(async move {
            let mut pending = true;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut executing = None;
                while let Ok(size) = stream.read_u32().await {
                    let mut bytes = vec![0; size as usize];
                    stream.read_exact(&mut bytes).await.unwrap();
                    let frame: Value = serde_json::from_slice(&bytes).unwrap();
                    let id = frame["request_id"].as_u64().unwrap();
                    let msg = &frame["message"];
                    if tx.send(msg.clone()).is_err() {
                        return;
                    }
                    let response = match (msg["type"].as_str().unwrap(), behavior) {
                        ("hello", Behavior::Silent) => continue,
                        ("hello", Behavior::Version) => json!({
                            "type": "hello_unsupported", "supported_versions": [1]
                        }),
                        ("hello", _) => json!({
                            "type": "hello_ok", "version": 2, "node_id": ID,
                            "capabilities": {"settle_grace_ms": 5000, "receipt_retention_ms": 0}
                        }),
                        ("describe", _) => description(&root, behavior),
                        ("execute", Behavior::AwaitCancel) => {
                            executing = Some(id);
                            continue;
                        }
                        ("cancel", _) => {
                            send(&mut stream, id, json!({"type":"cancel_ok"})).await;
                            let result = json!({"type":"execute_result","outcome":{"kind":"Cancelled"}});
                            send(&mut stream, executing.take().unwrap(), result).await;
                            continue;
                        }
                        ("execute", Behavior::Deadline) => {
                            let ms = msg["remaining_ms"].as_u64().unwrap();
                            tokio::time::sleep(Duration::from_millis(ms + 1)).await;
                            json!({"type":"execute_result","outcome":{"kind":"Deadline"}})
                        }
                        ("execute", Behavior::Disconnect | Behavior::Expired) => break,
                        ("execute", Behavior::HoldSecond) if msg["call_id"]["ordinal"] == 1 => continue,
                        ("execute", _) => json!({
                            "type":"execute_result","outcome":{
                                "kind":"Succeeded","content":3,
                                "receipt_summary":{"effects":effects(),"truncated":false}
                            }
                        }),
                        ("receipt", _) => {
                            let lookup = if matches!(behavior, Behavior::Expired) {
                                json!({"kind":"Expired","outcome":"Succeeded"})
                            } else if std::mem::take(&mut pending) {
                                json!({"kind":"Pending"})
                            } else {
                                json!({"kind":"Settled","receipt":{
                                    "call_id":msg["call_id"],"handle":"work","method":"write",
                                    "catalog_digest":DIGEST,"outcome":{"kind":"Succeeded","content":3},
                                    "effects":effects(),"truncated":false
                                }})
                            };
                            json!({"type":"receipt_result","lookup":lookup})
                        }
                        _ => break,
                    };
                    send(&mut stream, id, response).await;
                }
            }
        });
        Self {
            _runtime: runtime,
            requests,
        }
    }
}

fn description(root: &Path, behavior: Behavior) -> Value {
    let path = if matches!(behavior, Behavior::Overlap) {
        root.to_owned()
    } else {
        root.with_file_name("work")
    };
    let skills = if matches!(behavior, Behavior::Skills) {
        json!([{"name":"demo","description":"x".repeat(16 * 1024),"handle":"work","path":"SKILL.md"}])
    } else {
        json!([])
    };
    json!({
        "type":"describe_ok", "catalog_digest":DIGEST,
        "environment_summary":{"handles":[{
            "name":"work","kind":"WriteDir","effects":["Write"],
            "modes":["ReadWrite"],"attributes":{},"path":path
        }],"seams":[]},
        "private_paths":[],
        "ops":[{
            "handle_kind":"WriteDir","method":"write","docs":"写入并返回字节数",
            "params":[],"returns":{"Direct":"Int"},"effects":["Write"]
        }],
        "records":[], "skills":skills
    })
}

fn effects() -> Value {
    json!([{
        "handle":"work","kind":"Write",
        "changes":[{"target":"note.txt","action":"write","residue":"NotRetained"}]
    }])
}

async fn send(stream: &mut UnixStream, id: u64, message: Value) {
    let bytes = serde_json::to_vec(&json!({"request_id":id,"message":message})).unwrap();
    stream.write_u32(bytes.len() as u32).await.unwrap();
    stream.write_all(&bytes).await.unwrap();
}
