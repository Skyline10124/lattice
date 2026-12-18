// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_conversation::{
    SubcallChange, SubcallEffect, SubcallEffects as Effects, SubcallOutcome as Outcome, ToolError,
};
use lattice_cxp::{
    Change, EffectEntry, ExecuteOutcome as Execute, OutcomeKind, ReceiptSummary, Residue,
};

fn check_without_content(s: SubcallSettlement, outcome: Outcome, effects: Effects) {
    assert_eq!(s.outcome, outcome);
    assert_eq!(s.effects, effects);
    assert_eq!(s.content, None);
}

#[test]
fn failure_preserves_error_and_distinguishes_missing_from_empty_effects() {
    let catalog = catalog(None, vec![], vec![EffectKind::Write]);
    let error = lattice_cxp::ToolError::new("拒绝", "操作失败");
    let expected = Outcome::Failed {
        error: Some(ToolError {
            code: "拒绝".into(),
            message: "操作失败".into(),
        }),
    };
    let execution = Execute::Failed {
        error: error.clone(),
        receipt_summary: None,
    };
    check_without_content(
        settle::executed(&catalog, execution),
        expected.clone(),
        Effects::Unavailable,
    );

    let r = Receipt {
        outcome: ReceiptOutcome::Failed { error },
        ..receipt()
    };
    check_without_content(
        settle::receipt(&catalog, &id(0), r),
        expected,
        Effects::Complete { entries: vec![] },
    );
}

#[test]
fn reported_indeterminate_preserves_available_effects() {
    let execution = Execute::Indeterminate {
        reason: "未知".into(),
        receipt_summary: Some(ReceiptSummary::from_receipt(&receipt())),
    };
    check_without_content(
        settle::executed(&catalog(None, vec![], vec![]), execution),
        Outcome::Indeterminate,
        Effects::Complete { entries: vec![] },
    );
}

#[test]
fn expired_keeps_only_outcome_kind() {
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
        check_without_content(settle::expired(kind), expected, Effects::Unavailable);
    }
}

#[test]
fn effects_drop_diffs_and_preserve_both_sources_of_truncation() {
    let catalog = catalog(
        None,
        vec![],
        vec![EffectKind::Write, EffectKind::Exec, EffectKind::Emit],
    );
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
    let complete = Effects::Complete {
        entries: entries.clone(),
    };
    let trimmed = Effects::Truncated { entries };
    for (truncated, diff_size, expected) in [
        (false, 1, complete),
        (true, 1, trimmed.clone()),
        (false, 20000, trimmed),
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
            check_without_content(
                settle::executed(&catalog, result),
                Outcome::Deadline,
                expected.clone(),
            );
        }
        check_without_content(
            settle::receipt(&catalog, &id(0), r),
            Outcome::Deadline,
            expected,
        );
    }
}
