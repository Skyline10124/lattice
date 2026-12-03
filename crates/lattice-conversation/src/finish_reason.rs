// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 归一结束类别与单行、有界的 provider 原值。

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

/// 规范化后的结束原因原值的最大 UTF-8 字节数。
pub const MAX_FINISH_REASON_RAW_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReasonKind {
    Stop,
    ToolCalls,
    Length,
    ContextWindowExceeded,
    ContentFilter,
    Refusal,
    Incomplete,
    Other,
}

impl FinishReasonKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::ContextWindowExceeded => "context_window_exceeded",
            Self::ContentFilter => "content_filter",
            Self::Refusal => "refusal",
            Self::Incomplete => "incomplete",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for FinishReasonKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct FinishReason {
    kind: FinishReasonKind,
    raw: String,
}

impl FinishReason {
    /// 先折叠控制字符与空白，再按 UTF-8 边界截断；截断后的原因降为 Other。
    pub fn new(mut kind: FinishReasonKind, raw: &str) -> Self {
        let mut raw = fold_one_line(raw);
        if raw.len() > MAX_FINISH_REASON_RAW_BYTES {
            let mut end = MAX_FINISH_REASON_RAW_BYTES;
            while !raw.is_char_boundary(end) {
                end -= 1;
            }
            raw.truncate(end);
            // 截断可能留下词间空格，去掉它以保持规范化幂等和 serde 往返。
            if raw.ends_with(' ') {
                raw.pop();
            }
            kind = FinishReasonKind::Other;
        }
        Self { kind, raw }
    }

    pub fn stop() -> Self {
        Self::new(FinishReasonKind::Stop, "stop")
    }

    pub fn tool_calls() -> Self {
        Self::new(FinishReasonKind::ToolCalls, "tool_calls")
    }

    pub fn kind(&self) -> FinishReasonKind {
        self.kind
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FinishReasonError {
    #[error("结束原因原值为 {actual} 字节，超过 {MAX_FINISH_REASON_RAW_BYTES} 字节上限")]
    TooLong { actual: usize },
    #[error("结束原因原值包含控制字符")]
    ControlCharacter,
    #[error("结束原因原值包含未规范化的空白")]
    UnnormalizedWhitespace,
}

impl<'de> Deserialize<'de> for FinishReason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct FinishReasonWire {
            kind: FinishReasonKind,
            raw: String,
        }
        let wire = FinishReasonWire::deserialize(deserializer)?;
        validate_raw(&wire.raw).map_err(serde::de::Error::custom)?;
        Ok(Self {
            kind: wire.kind,
            raw: wire.raw,
        })
    }
}

fn validate_raw(raw: &str) -> Result<(), FinishReasonError> {
    if raw.len() > MAX_FINISH_REASON_RAW_BYTES {
        return Err(FinishReasonError::TooLong { actual: raw.len() });
    }
    if raw.chars().any(char::is_control) {
        return Err(FinishReasonError::ControlCharacter);
    }
    if raw.starts_with(' ')
        || raw.ends_with(' ')
        || raw.contains("  ")
        || raw.chars().any(|ch| ch.is_whitespace() && ch != ' ')
    {
        return Err(FinishReasonError::UnnormalizedWhitespace);
    }
    Ok(())
}

fn fold_one_line(raw: &str) -> String {
    let mut output = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !output.is_empty();
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            output.push(ch);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kinds_have_stable_wire_names() {
        for (kind, name) in [
            (FinishReasonKind::Stop, "stop"),
            (FinishReasonKind::ToolCalls, "tool_calls"),
            (FinishReasonKind::Length, "length"),
            (
                FinishReasonKind::ContextWindowExceeded,
                "context_window_exceeded",
            ),
            (FinishReasonKind::ContentFilter, "content_filter"),
            (FinishReasonKind::Refusal, "refusal"),
            (FinishReasonKind::Incomplete, "incomplete"),
            (FinishReasonKind::Other, "other"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
            assert_eq!(
                serde_json::from_value::<FinishReasonKind>(json!(name)).unwrap(),
                kind
            );
            assert_eq!(kind.as_str(), name);
            assert_eq!(kind.to_string(), name);
        }
    }

    #[test]
    fn normalization_folds_separators_before_bounding_utf8() {
        use FinishReasonKind::{Other, Stop};
        for (input, expected, kind) in [
            ("bad\n\0  reason\t".into(), "bad reason".into(), Stop),
            ("\r\n\t\0\u{85} \u{a0}\u{3000}".into(), "".into(), Stop),
            (
                " bad\u{1b}[31m\u{7f}\u{80}\u{9f} red\0 end ".into(),
                "bad [31m red end".into(),
                Stop,
            ),
            ("a\u{a0}\u{3000}b".into(), "a b".into(), Stop),
            ("a".repeat(64), "a".repeat(64), Stop),
            (format!(" \n{}\t", "a".repeat(64)), "a".repeat(64), Stop),
            ("a".repeat(65), "a".repeat(64), Other),
            (format!("{}界", "a".repeat(62)), "a".repeat(62), Other),
            (format!("{}é", "a".repeat(63)), "a".repeat(63), Other),
            (format!("{}😀", "a".repeat(61)), "a".repeat(61), Other),
            ("界".repeat(22), "界".repeat(21), Other),
            (format!("{} bc", "a".repeat(63)), "a".repeat(63), Other),
            (format!("{} 界", "a".repeat(61)), "a".repeat(61), Other),
        ] {
            let reason = FinishReason::new(Stop, &input);
            assert_eq!(reason.kind(), kind, "输入：{input:?}");
            assert_eq!(reason.raw(), expected, "输入：{input:?}");
            assert!(reason.raw().len() <= MAX_FINISH_REASON_RAW_BYTES);
            assert_eq!(FinishReason::new(reason.kind(), reason.raw()), reason);
            let wire = serde_json::to_value(&reason).unwrap();
            assert_eq!(wire, json!({"kind":kind, "raw":expected}));
            assert_eq!(
                serde_json::from_value::<FinishReason>(wire).unwrap(),
                reason
            );
        }
    }

    #[test]
    fn deserialize_rejects_noncanonical_raw_and_unknown_fields() {
        for raw in [
            "a".repeat(65),
            "界".repeat(22),
            "\0".into(),
            "\n".into(),
            "\u{1b}".into(),
            "\u{7f}".into(),
            "\u{85}".into(),
            " stop".into(),
            "stop ".into(),
            "a  b".into(),
            "\u{a0}".into(),
        ] {
            assert!(
                serde_json::from_value::<FinishReason>(json!({"kind":"stop", "raw":raw})).is_err(),
                "拒绝非法原值：{raw:?}"
            );
        }
        for wire in [
            json!({"kind":"stop", "raw":"stop", "extra":1}),
            json!({"kind":"unknown", "raw":"stop"}),
        ] {
            assert!(serde_json::from_value::<FinishReason>(wire).is_err());
        }
    }
}
