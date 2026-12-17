// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_conversation::{SubcallEffects, SubcallOutcome};
use lattice_cxp::{
    EffectEntry, ExecuteOutcome, MAX_OUTPUT_LIMIT, ReceiptLookup, ReceiptSummary, RejectCode,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};

async fn call(mount: &CxpMount, ordinal: u32) -> SubcallSettlement {
    mount
        .call(
            id(ordinal),
            "fs",
            "put",
            json!({"x":1}),
            deadline(),
            &AtomicBool::new(false),
        )
        .await
}

fn success() -> Response {
    Response::ExecuteResult {
        outcome: ExecuteOutcome::Succeeded {
            content: "好".into(),
            receipt_summary: ReceiptSummary::from_receipt(&receipt()),
        },
    }
}

fn duplicate() -> Response {
    Response::Rejected {
        code: RejectCode::DuplicateInvocation,
        message: "重复投递".into(),
    }
}

fn assert_success(result: SubcallSettlement) {
    assert_eq!(
        result.outcome,
        SubcallOutcome::Succeeded {
            content_bytes: Some(5)
        }
    );
    assert_eq!(result.effects, SubcallEffects::Complete { entries: vec![] });
    assert_eq!(result.content, Some(json!("好")));
}

fn assert_unknown(result: SubcallSettlement) {
    assert_eq!(result.outcome, SubcallOutcome::Indeterminate);
    assert_eq!(result.effects, SubcallEffects::Unavailable);
    assert_eq!(result.content, None);
}

fn assert_not_executed(result: SubcallSettlement) -> String {
    let SubcallOutcome::Failed { error: Some(error) } = result.outcome else {
        panic!("应确认没有执行")
    };
    assert_eq!(error.code, "not_executed");
    assert!(!error.message.is_empty());
    assert_eq!(result.effects, SubcallEffects::Complete { entries: vec![] });
    assert_eq!(result.content, None);
    error.message
}

impl Peer {
    async fn execute(&mut self, seq: u64, ordinal: u32) {
        let Request::Execute {
            call_id,
            catalog_digest,
            handle,
            method,
            arguments,
            remaining_ms,
            output_limit,
        } = self.request(seq).await
        else {
            panic!("应收到 execute")
        };
        assert_eq!(call_id, id(ordinal));
        assert_eq!(catalog_digest, digest());
        assert_eq!((handle.as_str(), method.as_str()), ("fs", "put"));
        assert_eq!(arguments, json!({"x":1}));
        assert!((1..=60_000).contains(&remaining_ms));
        assert_eq!(output_limit, MAX_OUTPUT_LIMIT);
    }

    async fn lookup(&mut self, seq: u64, lookup: ReceiptLookup) {
        assert_eq!(self.request(seq).await, Request::Receipt { call_id: id(0) });
        self.send(seq, Response::ReceiptResult { lookup }).await;
    }
}

#[tokio::test]
async fn execute_uses_frozen_catalog_and_remaining_budget() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    let (result, ()) = tokio::join!(call(&mount, 0), async {
        peer.execute(3, 0).await;
        peer.send(3, success()).await;
    });
    assert_success(result);
}

#[tokio::test]
async fn turn_deadline_bounds_settlement_without_sending_cancel() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    let end = Instant::now() + Duration::from_millis(200);
    let cancel = AtomicBool::new(false);
    let (result, ()) = tokio::join!(
        mount.call(id(0), "fs", "put", json!({"x":1}), end, &cancel),
        async {
            peer.execute(3, 0).await;
            peer.closed().await;
        }
    );
    assert_unknown(result);
    assert!(Instant::now() >= end + Duration::from_millis(100));
}

#[tokio::test]
async fn expired_settlement_sends_nothing_and_preserves_connection() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    let end = Instant::now() - Duration::from_secs(1);
    let result = mount
        .call(
            id(0),
            "fs",
            "put",
            json!({"x":1}),
            end,
            &AtomicBool::new(false),
        )
        .await;
    let message = assert_not_executed(result);
    assert!(message.contains("结算期限已过"), "{message}");

    // 原连接的下一帧应直接是第二次调用，编号也未被占用。
    let (result, ()) = tokio::join!(call(&mount, 1), async {
        peer.execute(3, 1).await;
        peer.send(3, success()).await;
    });
    assert_success(result);
}

#[tokio::test]
async fn duplicate_polls_until_settled_without_replay() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    let (result, ()) = tokio::join!(call(&mount, 0), async {
        peer.execute(3, 0).await;
        peer.send(3, duplicate()).await;
        peer.lookup(4, ReceiptLookup::Pending).await;
        peer.lookup(5, ReceiptLookup::Settled { receipt: receipt() })
            .await;
    });
    assert_success(result);
}

#[tokio::test]
async fn never_executed_confirms_the_fence_after_disconnect() {
    let f = Fixture::new();
    let (mount, listener, mut peer) = f.mounted(2000).await;
    let (result, ()) = tokio::join!(call(&mount, 0), async {
        peer.execute(3, 0).await;
        drop(peer);
        let mut interrupted = Peer::hello(&listener, NODE, 100).await;
        assert_eq!(
            interrupted.request(2).await,
            Request::Receipt { call_id: id(0) }
        );
        let disconnected = Instant::now();
        drop(interrupted);
        let mut new = Peer::hello(&listener, NODE, 100).await;
        assert!(disconnected.elapsed() >= Duration::from_millis(20));
        new.lookup(2, ReceiptLookup::NeverExecuted).await;
    });
    assert_not_executed(result);
}

#[tokio::test]
async fn cancel_ack_is_not_a_settlement() {
    for responds in [true, false] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(100).await;
        let cancel = AtomicBool::new(false);
        let end = deadline();
        let script = async {
            peer.execute(3, 0).await;
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(peer.request(4).await, Request::Cancel { call_id: id(0) });
            if responds {
                peer.send(4, Response::CancelOk).await;
                peer.send(
                    3,
                    Response::ExecuteResult {
                        outcome: ExecuteOutcome::Cancelled {
                            receipt_summary: None,
                        },
                    },
                )
                .await;
            } else {
                peer.closed().await;
            }
        };
        let (result, ()) = tokio::join!(
            mount.call(id(0), "fs", "put", json!({"x":1}), end, &cancel),
            script
        );
        if responds {
            assert_eq!(result.outcome, SubcallOutcome::Cancelled)
        } else {
            assert_unknown(result)
        }
        assert!(end.saturating_duration_since(Instant::now()) > Duration::from_secs(30));
    }
}

#[tokio::test]
async fn cancellation_preserves_partial_read_and_late_ack_is_matched() {
    for split in [2, 12] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(1000).await;
        let cancel = AtomicBool::new(false);
        let script = async {
            peer.execute(3, 0).await;
            let mut bytes = Vec::new();
            write_frame(
                &mut bytes,
                &Frame {
                    request_id: 3,
                    message: success(),
                },
            )
            .unwrap();
            peer.0.write_all(&bytes[..split]).await.unwrap();
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(peer.request(4).await, Request::Cancel { call_id: id(0) });
            peer.0.write_all(&bytes[split..]).await.unwrap();
            peer.execute(5, 1).await;
            peer.send(4, Response::CancelOk).await;
            peer.send(5, success()).await;
        };
        tokio::join!(
            async {
                assert_success(
                    mount
                        .call(id(0), "fs", "put", json!({"x":1}), deadline(), &cancel)
                        .await,
                );
                assert_success(call(&mount, 1).await);
            },
            script
        );
    }
}

#[tokio::test]
async fn disconnect_reconciles_on_original_instance_and_reuses_connection() {
    let f = Fixture::new();
    let (mount, listener, mut peer) = f.mounted(2000).await;
    let script = async {
        peer.execute(3, 0).await;
        drop(listener);
        drop(peer);
        tokio::time::sleep(Duration::from_millis(40)).await;
        fs::remove_file(node_socket_path(&f.home, mount.name())).unwrap();
        let listener = f.listen("demo");
        let mut new = Peer::hello(&listener, NODE, 100).await;
        new.lookup(2, ReceiptLookup::Settled { receipt: receipt() })
            .await;
        new.execute(3, 1).await;
        new.send(3, success()).await;
    };
    tokio::join!(
        async {
            assert_success(call(&mount, 0).await);
            assert_success(call(&mount, 1).await);
        },
        script
    );
}

#[tokio::test]
async fn reconnect_before_sending_or_report_not_executed() {
    for available in [true, false] {
        let f = Fixture::new();
        let (mount, listener, mut peer) = f.mounted(1000).await;
        let (result, ()) = tokio::join!(call(&mount, 0), async {
            peer.execute(3, 0).await;
            peer.send(3, success()).await;
        });
        assert_success(result);
        drop(peer);
        if available {
            let (result, ()) = tokio::join!(call(&mount, 1), async {
                let mut new = Peer::hello(&listener, NODE, 100).await;
                new.execute(2, 1).await;
                new.send(2, success()).await;
            });
            assert_success(result);
        } else {
            drop(listener);
            assert_not_executed(call(&mount, 1).await);
        }
    }
}

#[tokio::test]
async fn disconnect_with_changed_or_missing_instance_returns_early() {
    for changed in [true, false] {
        let f = Fixture::new();
        let (mount, listener, mut peer) = f.mounted(if changed { 2000 } else { 100 }).await;
        let start = Instant::now();
        let (result, ()) = tokio::join!(call(&mount, 0), async {
            peer.execute(3, 0).await;
            if changed {
                drop(peer);
                Peer::hello(&listener, OTHER, 100).await.closed().await;
            } else {
                drop(listener);
                drop(peer);
            }
        });
        assert_unknown(result);
        assert!(start.elapsed() < Duration::from_secs(30));
    }
}

#[tokio::test]
async fn protocol_errors_close_connection() {
    for violation in [
        "越权",
        "编号",
        "变体",
        "坏帧",
        "调用身份",
        "目录摘要",
        "回执越权",
    ] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(100).await;
        let script = async {
            peer.execute(3, 0).await;
            match violation {
                "越权" => {
                    let mut r = receipt();
                    r.effects
                        .push(EffectEntry::new("fs", EffectKind::Exec, vec![]).unwrap());
                    peer.send(
                        3,
                        Response::ExecuteResult {
                            outcome: ExecuteOutcome::Cancelled {
                                receipt_summary: Some(ReceiptSummary::from_receipt(&r)),
                            },
                        },
                    )
                    .await;
                }
                "编号" => peer.send(9, success()).await,
                "变体" => peer.send(3, Response::CancelOk).await,
                "坏帧" => peer.0.write_all(&[0; 4]).await.unwrap(),
                _ => {
                    let mut r = receipt();
                    match violation {
                        "调用身份" => r.call_id = id(1),
                        "目录摘要" => {
                            r.catalog_digest = CatalogDigest::from_sha256_bytes([1; 32])
                        }
                        _ => r
                            .effects
                            .push(EffectEntry::new("other", EffectKind::Write, vec![]).unwrap()),
                    }
                    peer.send(3, duplicate()).await;
                    peer.lookup(4, ReceiptLookup::Settled { receipt: r }).await;
                }
            }
            peer.closed().await;
        };
        let (result, ()) = tokio::join!(call(&mount, 0), script);
        assert_unknown(result);
    }
}

#[tokio::test]
async fn oversized_execute_is_never_sent() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    assert_not_executed(
        mount
            .call(
                id(0),
                "fs",
                "put",
                "x".repeat(8 * 1024 * 1024).into(),
                deadline(),
                &AtomicBool::new(false),
            )
            .await,
    );
    drop(mount);
    peer.closed().await;
}
