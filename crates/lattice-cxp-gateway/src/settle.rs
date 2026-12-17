// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 先按冻结的授权核对全部效果，再将协议结局转为子调用记录和返回值。

use lattice_conversation::{
    SubcallChange, SubcallEffect, SubcallEffects, SubcallOutcome, ToolError, canonical_json,
};
use lattice_cxp::{
    CallId, DescribeOk, EffectEntry, EffectKind, ExecuteOutcome, OutcomeKind, Receipt,
    ReceiptOutcome, ReceiptSummary, Residue,
};
use serde_json::Value;

pub struct SubcallSettlement {
    pub outcome: SubcallOutcome,
    pub effects: SubcallEffects,
    pub content: Option<Value>,
}

pub(crate) fn rejected(code: &str, message: String) -> SubcallSettlement {
    SubcallSettlement {
        outcome: SubcallOutcome::Failed {
            error: Some(ToolError {
                code: code.into(),
                message,
            }),
        },
        effects: SubcallEffects::Complete { entries: vec![] },
        content: None,
    }
}

pub(crate) fn not_executed(message: String) -> SubcallSettlement {
    rejected("not_executed", message)
}

pub(crate) fn indeterminate() -> SubcallSettlement {
    expired(OutcomeKind::Indeterminate)
}

pub(crate) fn expired(kind: OutcomeKind) -> SubcallSettlement {
    let outcome = match kind {
        OutcomeKind::Succeeded => SubcallOutcome::Succeeded {
            content_bytes: None,
        },
        OutcomeKind::Failed => SubcallOutcome::Failed { error: None },
        OutcomeKind::Cancelled => SubcallOutcome::Cancelled,
        OutcomeKind::Deadline => SubcallOutcome::Deadline,
        OutcomeKind::Indeterminate => SubcallOutcome::Indeterminate,
    };
    SubcallSettlement {
        outcome,
        effects: SubcallEffects::Unavailable,
        content: None,
    }
}

fn permitted(description: &DescribeOk, entries: &[EffectEntry]) -> bool {
    let handles = description.environment_summary().handles();
    entries.iter().all(|entry| {
        handles
            .iter()
            .any(|h| h.name == entry.handle() && h.effects.contains(&entry.kind()))
    })
}

pub(crate) fn executed(description: &DescribeOk, result: ExecuteOutcome) -> SubcallSettlement {
    let (outcome, summary) = match result {
        ExecuteOutcome::Succeeded {
            content,
            receipt_summary,
        } => (ReceiptOutcome::Succeeded { content }, Some(receipt_summary)),
        ExecuteOutcome::Failed {
            error,
            receipt_summary,
        } => (ReceiptOutcome::Failed { error }, receipt_summary),
        ExecuteOutcome::Cancelled { receipt_summary } => {
            (ReceiptOutcome::Cancelled, receipt_summary)
        }
        ExecuteOutcome::Deadline { receipt_summary } => (ReceiptOutcome::Deadline, receipt_summary),
        ExecuteOutcome::Indeterminate {
            reason,
            receipt_summary,
        } => (ReceiptOutcome::Indeterminate { reason }, receipt_summary),
    };
    let effects = match summary {
        Some(s) if permitted(description, s.effects()) => effects(&s, false),
        Some(_) => return indeterminate(),
        None => SubcallEffects::Unavailable,
    };
    settled(outcome, effects)
}

pub(crate) fn receipt(description: &DescribeOk, id: &CallId, r: Receipt) -> SubcallSettlement {
    if r.call_id != *id
        || &r.catalog_digest != description.catalog_digest()
        || !permitted(description, &r.effects)
    {
        return indeterminate();
    }
    let summary = ReceiptSummary::from_receipt(&r);
    settled(r.outcome, effects(&summary, r.truncated))
}

fn settled(result: ReceiptOutcome, effects: SubcallEffects) -> SubcallSettlement {
    let (outcome, content) = match result {
        ReceiptOutcome::Succeeded { content } => (
            SubcallOutcome::Succeeded {
                content_bytes: Some(canonical_json(&content).len() as u64),
            },
            Some(content),
        ),
        ReceiptOutcome::Failed { error } => (
            SubcallOutcome::Failed {
                error: Some(ToolError {
                    code: error.code,
                    message: error.message,
                }),
            },
            None,
        ),
        ReceiptOutcome::Cancelled => (SubcallOutcome::Cancelled, None),
        ReceiptOutcome::Deadline => (SubcallOutcome::Deadline, None),
        ReceiptOutcome::Indeterminate { .. } => (SubcallOutcome::Indeterminate, None),
    };
    SubcallSettlement {
        outcome,
        effects,
        content,
    }
}

fn effects(summary: &ReceiptSummary, truncated: bool) -> SubcallEffects {
    let entries = summary
        .effects()
        .iter()
        .map(|entry| SubcallEffect {
            handle: entry.handle().into(),
            kind: match entry.kind() {
                EffectKind::Write => "write",
                EffectKind::Exec => "exec",
                EffectKind::Emit => "emit",
            }
            .into(),
            changes: entry
                .changes()
                .iter()
                .map(|c| SubcallChange {
                    target: c.target.clone(),
                    action: c.action.clone(),
                    residue: match c.residue {
                        Residue::None => "none",
                        Residue::NotRetained => "not_retained",
                        Residue::Regenerable => "regenerable",
                        Residue::InternalState => "internal_state",
                        Residue::External => "external",
                    }
                    .into(),
                })
                .collect(),
        })
        .collect();
    if truncated || summary.is_truncated() {
        SubcallEffects::Truncated { entries }
    } else {
        SubcallEffects::Complete { entries }
    }
}
