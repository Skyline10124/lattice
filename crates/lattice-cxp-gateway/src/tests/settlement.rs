// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_conversation::{
    SubcallChange, SubcallEffect, SubcallEffects as Effects, SubcallOutcome as Outcome, ToolError,
};
use lattice_cxp::{
    Change, EffectEntry, ExecuteOutcome as Execute, OutcomeKind, ReceiptSummary, RejectCode,
    Residue,
};
use serde_json::{Value, json};

fn check(s: SubcallSettlement, outcome: Outcome, effects: Effects, content: Option<Value>) {
    assert_eq!(s.outcome, outcome);
    assert_eq!(s.effects, effects);
    assert_eq!(s.content, content);
}

fn failed(code: &str, message: &str) -> Outcome {
    Outcome::Failed {
        error: Some(ToolError {
            code: code.into(),
            message: message.into(),
        }),
    }
}

#[test]
fn execute_and_receipt_share_outcomes_but_only_success_returns_content() {
    let desc = description(None, vec![]);
    let error = lattice_cxp::ToolError::new("拒绝", "操作失败");
    let summary = ReceiptSummary::from_receipt(&receipt());
    let complete = Effects::Complete { entries: vec![] };
    for (execution, result, expected, content) in [
        (
            Execute::Succeeded {
                content: json!("好"),
                receipt_summary: summary.clone(),
            },
            ReceiptOutcome::Succeeded {
                content: json!("好"),
            },
            Outcome::Succeeded {
                content_bytes: Some(5),
            },
            Some(json!("好")),
        ),
        (
            Execute::Failed {
                error: error.clone(),
                receipt_summary: Some(summary.clone()),
            },
            ReceiptOutcome::Failed {
                error: error.clone(),
            },
            failed("拒绝", "操作失败"),
            None,
        ),
        (
            Execute::Cancelled {
                receipt_summary: Some(summary.clone()),
            },
            ReceiptOutcome::Cancelled,
            Outcome::Cancelled,
            None,
        ),
        (
            Execute::Deadline {
                receipt_summary: Some(summary.clone()),
            },
            ReceiptOutcome::Deadline,
            Outcome::Deadline,
            None,
        ),
        (
            Execute::Indeterminate {
                reason: "未知".into(),
                receipt_summary: Some(summary),
            },
            ReceiptOutcome::Indeterminate {
                reason: "未知".into(),
            },
            Outcome::Indeterminate,
            None,
        ),
    ] {
        check(
            settle::executed(&desc, execution),
            expected.clone(),
            complete.clone(),
            content.clone(),
        );
        check(
            settle::receipt(
                &desc,
                &id(0),
                Receipt {
                    outcome: result,
                    ..receipt()
                },
            ),
            expected,
            complete.clone(),
            content,
        );
    }
    for (execution, expected) in [
        (
            Execute::Failed {
                error,
                receipt_summary: None,
            },
            failed("拒绝", "操作失败"),
        ),
        (
            Execute::Cancelled {
                receipt_summary: None,
            },
            Outcome::Cancelled,
        ),
        (
            Execute::Deadline {
                receipt_summary: None,
            },
            Outcome::Deadline,
        ),
        (
            Execute::Indeterminate {
                reason: "未知".into(),
                receipt_summary: None,
            },
            Outcome::Indeterminate,
        ),
    ] {
        check(
            settle::executed(&desc, execution),
            expected,
            Effects::Unavailable,
            None,
        );
    }
}

#[test]
fn expired_rejected_and_unconfirmed_outcomes() {
    for (kind, expected) in [
        (
            OutcomeKind::Succeeded,
            Outcome::Succeeded {
                content_bytes: None,
            },
        ),
        (OutcomeKind::Failed, Outcome::Failed { error: None }),
        (OutcomeKind::Cancelled, Outcome::Cancelled),
        (OutcomeKind::Deadline, Outcome::Deadline),
        (OutcomeKind::Indeterminate, Outcome::Indeterminate),
    ] {
        check(settle::expired(kind), expected, Effects::Unavailable, None);
    }
    for (result, code) in [
        (
            settle::rejected(RejectCode::CatalogMismatch.as_str(), "原因".into()),
            "CatalogMismatch",
        ),
        (
            settle::rejected(RejectCode::InvalidRequest.as_str(), "原因".into()),
            "InvalidRequest",
        ),
        (settle::not_executed("原因".into()), "not_executed"),
    ] {
        check(
            result,
            failed(code, "原因"),
            Effects::Complete { entries: vec![] },
            None,
        );
    }
    check(
        settle::indeterminate(),
        Outcome::Indeterminate,
        Effects::Unavailable,
        None,
    );
}

#[test]
fn effects_drop_diffs_and_preserve_both_sources_of_truncation() {
    let mut handle = description(None, vec![]).environment_summary().handles()[0].clone();
    handle.effects = vec![EffectKind::Write, EffectKind::Exec, EffectKind::Emit];
    let desc = DescribeOk::new(
        digest(),
        EnvironmentSummary::new(vec![handle], vec![]).unwrap(),
        vec![],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let expected = |kind: &str, residues: &[&str]| SubcallEffect {
        handle: "fs".into(),
        kind: kind.into(),
        changes: residues
            .iter()
            .map(|r| SubcallChange {
                target: "目标".into(),
                action: "动作".into(),
                residue: (*r).into(),
            })
            .collect(),
    };
    let entries = vec![
        expected("write", &["none", "not_retained", "regenerable"]),
        expected("exec", &["internal_state"]),
        expected("emit", &["external"]),
    ];
    for (truncated, diff_size, expected) in [
        (
            false,
            1,
            Effects::Complete {
                entries: entries.clone(),
            },
        ),
        (
            true,
            1,
            Effects::Truncated {
                entries: entries.clone(),
            },
        ),
        (false, 20000, Effects::Truncated { entries }),
    ] {
        let change = |residue| Change {
            target: "目标".into(),
            action: "动作".into(),
            diff: Some("x".repeat(diff_size)),
            diff_truncated: false,
            residue,
        };
        let effects = vec![
            EffectEntry::new(
                "fs",
                EffectKind::Write,
                vec![
                    change(Residue::None),
                    change(Residue::NotRetained),
                    change(Residue::Regenerable),
                ],
            )
            .unwrap(),
            EffectEntry::new("fs", EffectKind::Exec, vec![change(Residue::InternalState)]).unwrap(),
            EffectEntry::new("fs", EffectKind::Emit, vec![change(Residue::External)]).unwrap(),
        ];
        let r = Receipt {
            effects,
            truncated,
            outcome: ReceiptOutcome::Deadline,
            ..receipt()
        };
        if !truncated {
            let result = Execute::Deadline {
                receipt_summary: Some(ReceiptSummary::from_receipt(&r)),
            };
            check(
                settle::executed(&desc, result),
                Outcome::Deadline,
                expected.clone(),
                None,
            );
        }
        check(
            settle::receipt(&desc, &id(0), r),
            Outcome::Deadline,
            expected,
            None,
        );
    }
}
