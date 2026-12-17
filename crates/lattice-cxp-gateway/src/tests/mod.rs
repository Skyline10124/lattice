// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

mod calls;
mod open;
mod settlement;

use super::*;
use lattice_cxp::{
    CXP_VERSION, CallId, Capabilities, CatalogDigest, EffectKind, EnvironmentSummary, Frame,
    Handle, Mode, Receipt, ReceiptOutcome, Request, Response, decode_frame_body, decode_frame_len,
    write_frame,
};
use std::{fs, os::unix::fs::PermissionsExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

const NODE: &str = "c3308295-9780-4d98-a8a2-73c6ca3e169a";
const OTHER: &str = "1561ebc0-5c42-49b8-baf3-6e550b0915b5";
fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn name(s: &str) -> NodeName {
    NodeName::parse(s).unwrap()
}

fn digest() -> CatalogDigest {
    CatalogDigest::from_sha256_bytes([9; 32])
}

fn id(ordinal: u32) -> CallId {
    CallId {
        invocation_id: "865fd6a4-036c-4703-8c21-7ca31da41faa".into(),
        ordinal,
    }
}

fn receipt() -> Receipt {
    Receipt {
        call_id: id(0),
        handle: "fs".into(),
        method: "put".into(),
        catalog_digest: digest(),
        outcome: ReceiptOutcome::Succeeded {
            content: "好".into(),
        },
        effects: vec![],
        truncated: false,
    }
}

fn description(path: Option<&Path>, private: Vec<PathBuf>) -> DescribeOk {
    description_with_effects(path, private, vec![EffectKind::Write])
}

fn description_with_effects(
    path: Option<&Path>,
    private: Vec<PathBuf>,
    effects: Vec<EffectKind>,
) -> DescribeOk {
    let handle = Handle {
        name: "fs".into(),
        kind: "Files".into(),
        effects,
        modes: vec![Mode::ReadWrite],
        attributes: Default::default(),
        path: path.map(Path::to_owned),
    };
    DescribeOk::new(
        digest(),
        EnvironmentSummary::new(vec![handle], vec![]).unwrap(),
        private,
        vec![],
        vec![],
        vec![],
    )
    .unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    gateway: CxpGateway,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let nodes = home.join(".lattice/nodes");
        fs::create_dir_all(&nodes).unwrap();
        fs::set_permissions(nodes, fs::Permissions::from_mode(0o700)).unwrap();
        let layout = StateLayout::in_state_root(&root);
        fs::create_dir(layout.lattice_root()).unwrap();
        let gateway = CxpGateway::new(
            Some(home.clone()),
            layout,
            rustix::process::geteuid().as_raw(),
        );
        Self {
            _dir: dir,
            root,
            home,
            gateway,
        }
    }

    fn listen(&self, node: &str) -> UnixListener {
        UnixListener::bind(node_socket_path(&self.home, &name(node))).unwrap()
    }

    async fn mounted(&self, grace: u64) -> (CxpMount, UnixListener, Peer) {
        let listener = self.listen("demo");
        let names = [name("demo")];
        let (mounts, peer) = tokio::join!(
            self.gateway.open(&names, deadline()),
            Peer::open(&listener, NODE, grace, description(None, vec![]))
        );
        (mounts.unwrap().pop().unwrap(), listener, peer)
    }
}

fn frame_bytes(request_id: u64, message: impl serde::Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_frame(
        &mut bytes,
        &Frame {
            request_id,
            message,
        },
    )
    .unwrap();
    bytes
}

struct Peer(UnixStream);
impl Peer {
    async fn accept_hello(listener: &UnixListener) -> Self {
        let mut peer = Self(listener.accept().await.unwrap().0);
        assert_eq!(
            peer.request(1).await,
            Request::Hello {
                supported_versions: vec![CXP_VERSION]
            }
        );
        peer
    }

    async fn hello(listener: &UnixListener, node: &str, grace: u64) -> Self {
        let mut peer = Self::accept_hello(listener).await;
        peer.send(
            1,
            Response::HelloOk {
                version: CXP_VERSION,
                node_id: node.into(),
                capabilities: Capabilities {
                    settle_grace_ms: grace,
                    receipt_retention_ms: 60000,
                },
            },
        )
        .await;
        peer
    }

    async fn open(
        listener: &UnixListener,
        node: &str,
        grace: u64,
        description: DescribeOk,
    ) -> Self {
        let mut peer = Self::hello(listener, node, grace).await;
        assert_eq!(peer.request(2).await, Request::Describe);
        peer.send(2, Response::DescribeOk(description)).await;
        peer
    }

    async fn request(&mut self, expected: u64) -> Request {
        let mut prefix = [0; 4];
        self.0.read_exact(&mut prefix).await.unwrap();
        let mut body = vec![0; decode_frame_len(prefix).unwrap()];
        self.0.read_exact(&mut body).await.unwrap();
        let frame = decode_frame_body(&body).unwrap();
        assert_eq!(frame.request_id, expected);
        frame.message
    }

    async fn send(&mut self, request_id: u64, message: impl serde::Serialize) {
        self.0
            .write_all(&frame_bytes(request_id, message))
            .await
            .unwrap();
    }

    async fn closed(&mut self) {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), self.0.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}
