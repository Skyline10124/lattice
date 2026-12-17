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

fn assert_rejected(result: SubcallSettlement, code: &str) -> String {
    let SubcallOutcome::Failed { error: Some(error) } = result.outcome else {
        panic!("应返回失败及错误详情")
    };
    assert_eq!(error.code, code);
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
async fn rejection_preserves_error_without_querying_receipt() {
    for (code, expected) in [
        (RejectCode::CatalogMismatch, "CatalogMismatch"),
        (RejectCode::InvalidRequest, "InvalidRequest"),
    ] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(100).await;
        let reply = Response::Rejected {
            code,
            message: "原因".into(),
        };
        let (result, ()) = tokio::join!(async move { call(&mount, 0).await }, async {
            peer.execute(3, 0).await;
            peer.send(3, reply).await;
            peer.closed().await;
        });
        assert_eq!(assert_rejected(result, expected), "原因");
    }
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
    let cancel = AtomicBool::new(false);
    let result = mount
        .call(id(0), "fs", "put", json!({"x":1}), end, &cancel)
        .await;
    let message = assert_rejected(result, "not_executed");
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
    assert_rejected(result, "not_executed");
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
                let outcome = ExecuteOutcome::Cancelled {
                    receipt_summary: None,
                };
                peer.send(3, Response::ExecuteResult { outcome }).await;
            } else {
                peer.closed().await;
            }
        };
        let (result, ()) = tokio::join!(
            mount.call(id(0), "fs", "put", json!({"x":1}), end, &cancel),
            script
        );
        if responds {
            assert_eq!(result.outcome, SubcallOutcome::Cancelled);
            assert_eq!(result.effects, SubcallEffects::Unavailable);
            assert_eq!(result.content, None);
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
            let bytes = frame_bytes(3, success());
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
    for instance in [Some(NODE), Some(OTHER), None] {
        let f = Fixture::new();
        let (mount, listener, mut peer) = f.mounted(1000).await;
        let (result, ()) = tokio::join!(call(&mount, 0), async {
            peer.execute(3, 0).await;
            peer.send(3, success()).await;
        });
        assert_success(result);
        drop(peer);
        let Some(node) = instance else {
            drop(listener);
            assert_rejected(call(&mount, 1).await, "not_executed");
            continue;
        };
        let (result, ()) = tokio::join!(call(&mount, 1), async {
            let mut new = Peer::hello(&listener, node, 100).await;
            if node == NODE {
                new.execute(2, 1).await;
                new.send(2, success()).await;
            } else {
                new.closed().await;
            }
        });
        if node == NODE {
            assert_success(result);
        } else {
            assert_rejected(result, "not_executed");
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
async fn invalid_execute_replies_close_connection() {
    let unauthorized = Receipt {
        effects: vec![EffectEntry::new("fs", EffectKind::Exec, vec![]).unwrap()],
        ..receipt()
    };
    let outcome = ExecuteOutcome::Cancelled {
        receipt_summary: Some(ReceiptSummary::from_receipt(&unauthorized)),
    };
    for bytes in [
        frame_bytes(3, Response::ExecuteResult { outcome }),
        frame_bytes(9, success()),
        frame_bytes(3, Response::CancelOk),
        vec![0; 4], // 长度为零的坏帧
    ] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(100).await;
        let (result, ()) = tokio::join!(call(&mount, 0), async {
            peer.execute(3, 0).await;
            peer.0.write_all(&bytes).await.unwrap();
            peer.closed().await;
        });
        assert_unknown(result);
    }
}

#[tokio::test]
async fn mismatched_or_unauthorized_receipts_close_connection() {
    for receipt in [
        Receipt {
            call_id: id(1),
            ..receipt()
        },
        Receipt {
            catalog_digest: CatalogDigest::from_sha256_bytes([1; 32]),
            ..receipt()
        },
        Receipt {
            effects: vec![EffectEntry::new("other", EffectKind::Write, vec![]).unwrap()],
            ..receipt()
        },
    ] {
        let f = Fixture::new();
        let (mount, _, mut peer) = f.mounted(100).await;
        let (result, ()) = tokio::join!(call(&mount, 0), async {
            peer.execute(3, 0).await;
            peer.send(3, duplicate()).await;
            peer.lookup(4, ReceiptLookup::Settled { receipt }).await;
            peer.closed().await;
        });
        assert_unknown(result);
    }
}

#[tokio::test]
async fn oversized_execute_is_never_sent() {
    let f = Fixture::new();
    let (mount, _, mut peer) = f.mounted(100).await;
    let args = "x".repeat(8 * 1024 * 1024).into();
    let cancel = AtomicBool::new(false);
    let result = mount
        .call(id(0), "fs", "put", args, deadline(), &cancel)
        .await;
    assert_rejected(result, "not_executed");
    drop(mount);
    peer.closed().await;
}
