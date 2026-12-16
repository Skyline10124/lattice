// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 调用槽位内按序号保存的子调用及其回执摘要。

use crate::{ToolError, canonical_json, result::redacted_debug};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const PREVIEW_BYTES: usize = 1024;

/// 分发前准备的记录，序号由会话库在追加时分配。
pub struct SubcallDispatch {
    node_name: String,
    handle: String,
    method: String,
    arguments_preview: String,
    arguments_bytes: u64,
}

impl SubcallDispatch {
    pub fn new(node_name: String, handle: String, method: String, arguments: &Value) -> Self {
        let mut arguments_preview = canonical_json(arguments);
        let arguments_bytes = arguments_preview.len() as u64;
        arguments_preview.truncate(arguments_preview.floor_char_boundary(PREVIEW_BYTES));
        Self {
            node_name,
            handle,
            method,
            arguments_preview,
            arguments_bytes,
        }
    }

    pub fn into_record(self, ordinal: u32) -> SubcallRecord {
        SubcallRecord {
            ordinal,
            node_name: self.node_name,
            handle: self.handle,
            method: self.method,
            arguments_preview: self.arguments_preview,
            arguments_bytes: self.arguments_bytes,
            stage: SubcallStage::Dispatched,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubcallRecord {
    pub ordinal: u32,
    pub node_name: String,
    pub handle: String,
    pub method: String,
    pub arguments_preview: String,
    pub arguments_bytes: u64,
    pub stage: SubcallStage,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubcallStage {
    Dispatched,
    Settled {
        outcome: SubcallOutcome,
        effects: SubcallEffects,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubcallOutcome {
    Succeeded { content_bytes: Option<u64> },
    Failed { error: Option<ToolError> },
    Cancelled,
    Deadline,
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "completeness", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubcallEffects {
    Complete { entries: Vec<SubcallEffect> },
    Truncated { entries: Vec<SubcallEffect> },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubcallEffect {
    pub handle: String,
    pub kind: String,
    pub changes: Vec<SubcallChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubcallChange {
    pub target: String,
    pub action: String,
    pub residue: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IncompleteReason {
    Indeterminate,
    Truncated,
    Unavailable,
}

impl SubcallRecord {
    pub fn call_name(&self) -> String {
        format!("{}.{}.{}", self.node_name, self.handle, self.method)
    }

    /// 模型与界面共用已知条目和不完整原因的优先级。
    pub fn known_effects(&self) -> (&[SubcallEffect], Option<IncompleteReason>) {
        let SubcallStage::Settled { outcome, effects } = &self.stage else {
            return (&[], Some(IncompleteReason::Indeterminate));
        };
        let (entries, reason) = match effects {
            SubcallEffects::Complete { entries } => (entries.as_slice(), None),
            SubcallEffects::Truncated { entries } => {
                (entries.as_slice(), Some(IncompleteReason::Truncated))
            }
            SubcallEffects::Unavailable => (&[][..], Some(IncompleteReason::Unavailable)),
        };
        if matches!(outcome, SubcallOutcome::Indeterminate) {
            (entries, Some(IncompleteReason::Indeterminate))
        } else {
            (entries, reason)
        }
    }
}

redacted_debug!(SubcallDispatch, SubcallRecord, SubcallStage, SubcallOutcome);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_ends_at_utf8_boundary_and_counts_full_json() {
        for n in [1013, 1016, 1017] {
            let value = "a".repeat(n);
            let args = serde_json::json!({"x": format!("{value}中")});
            let full = format!(r#"{{"x":"{value}中"}}"#);
            let record = SubcallDispatch::new("本地".into(), "fs".into(), "read".into(), &args)
                .into_record(0);
            assert_eq!(record.arguments_bytes, full.len() as u64);
            let expected = if n == 1013 {
                full
            } else {
                format!(r#"{{"x":"{value}"#)
            };
            assert_eq!(record.arguments_preview, expected);
        }
    }
}
