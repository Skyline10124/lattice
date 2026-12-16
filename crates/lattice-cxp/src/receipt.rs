// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 完整回执与单帧上限截断、`residue` 约束与 16 KiB 回执摘要裁剪。

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::digest::CatalogDigest;
use crate::environment::EffectKind;
use crate::frame::{Frame, MAX_FRAME_BYTES, json_len_within};
use crate::message::{CallId, OutcomeKind, ReceiptLookup, Response, ToolError};

/// `receipt_summary` 紧凑 JSON 序列化的最大字节数（16 KiB）。
pub(crate) const MAX_RECEIPT_SUMMARY_BYTES: usize = 16 * 1024;

/// 变更项的残余（没有逆或逆所需材料未被保留的部分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Residue {
    None,
    NotRetained,
    Regenerable,
    InternalState,
    External,
}

/// 依据协议表核对 `residue` 是否允许出现在指定的 `EffectKind` 下。
const fn is_residue_allowed(kind: EffectKind, residue: Residue) -> bool {
    match kind {
        EffectKind::Write => matches!(
            residue,
            Residue::None | Residue::NotRetained | Residue::Regenerable | Residue::InternalState
        ),
        EffectKind::Exec => matches!(residue, Residue::InternalState | Residue::External),
        EffectKind::Emit => matches!(residue, Residue::External),
    }
}

/// 完整回执中的最终结局（不递归包含 `receipt_summary`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ReceiptOutcome {
    Succeeded { content: serde_json::Value },
    Failed { error: ToolError },
    Cancelled,
    Deadline,
    Indeterminate { reason: String },
}

impl ReceiptOutcome {
    /// 由最终结局推导 [`OutcomeKind`]。
    pub const fn kind(&self) -> OutcomeKind {
        match self {
            Self::Succeeded { .. } => OutcomeKind::Succeeded,
            Self::Failed { .. } => OutcomeKind::Failed,
            Self::Cancelled => OutcomeKind::Cancelled,
            Self::Deadline => OutcomeKind::Deadline,
            Self::Indeterminate { .. } => OutcomeKind::Indeterminate,
        }
    }
}

/// 单个效果条目中的变更项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub target: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default)]
    pub diff_truncated: bool,
    pub residue: Residue,
}

/// 一次调用针对单个句柄及效果种类的变更记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectEntry {
    handle: String,
    kind: EffectKind,
    changes: Vec<Change>,
}

/// 构造或解码 [`EffectEntry`] 时的校验错误。
#[derive(Debug, PartialEq, Eq)]
pub enum EffectEntryError {
    InvalidResidue { kind: EffectKind, residue: Residue },
    MissingExternalDescription,
}

impl fmt::Display for EffectEntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidResidue { kind, residue } => {
                write!(f, "效果种类 {kind:?} 不允许携带残余 {residue:?}")
            }
            Self::MissingExternalDescription => {
                write!(f, "外部影响必须提供非空的目标与动作描述")
            }
        }
    }
}

impl std::error::Error for EffectEntryError {}

impl EffectEntry {
    /// 构造并校验效果条目与各变更项的 `residue` 合法范围。
    pub fn new(
        handle: impl Into<String>,
        kind: EffectKind,
        changes: Vec<Change>,
    ) -> Result<Self, EffectEntryError> {
        for change in &changes {
            if !is_residue_allowed(kind, change.residue) {
                return Err(EffectEntryError::InvalidResidue {
                    kind,
                    residue: change.residue,
                });
            }
            if change.residue == Residue::External
                && (change.target.is_empty() || change.action.is_empty())
            {
                return Err(EffectEntryError::MissingExternalDescription);
            }
        }
        Ok(Self {
            handle: handle.into(),
            kind,
            changes,
        })
    }

    pub fn handle(&self) -> &str {
        &self.handle
    }

    pub fn kind(&self) -> EffectKind {
        self.kind
    }

    pub fn changes(&self) -> &[Change] {
        &self.changes
    }
}

#[derive(Deserialize)]
struct RawEffectEntry {
    handle: String,
    kind: EffectKind,
    changes: Vec<Change>,
}

impl<'de> Deserialize<'de> for EffectEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawEffectEntry::deserialize(deserializer)?;
        Self::new(raw.handle, raw.kind, raw.changes).map_err(serde::de::Error::custom)
    }
}

/// 节点持久化保存的完整调用回执（不记 `seam` 跨越）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub call_id: CallId,
    pub handle: String,
    pub method: String,
    pub catalog_digest: CatalogDigest,
    pub outcome: ReceiptOutcome,
    pub effects: Vec<EffectEntry>,
    /// 为 `true` 时表示回执已按单帧上限截断，被截去的内容不能经 `receipt` 取回。
    pub truncated: bool,
}

impl Receipt {
    /// 由最终结局推导 [`OutcomeKind`]。
    pub const fn outcome_kind(&self) -> OutcomeKind {
        self.outcome.kind()
    }

    /// 超出单帧时先裁剪差异，再裁剪条目。调用身份与结局本身过大时仍由编码器拒绝。
    pub fn truncate_to_frame(mut self) -> Self {
        let max_len = max_receipt_len();
        // 计长超过上限即停止并返回 `None`，大回执不必整份序列化。
        let fits = json_len_within(&self, max_len)
            .expect("回执序列化不应失败")
            .is_some();
        if fits {
            return self;
        }

        // 计算骨架长度时 `truncated` 取 `false`，比最终写出的 `true` 长一字节。预算因此少一字节：
        // 条目必定有内容被裁掉，不会全部保留、只因标记变短就放进单帧，却又标成已截断。
        let effects = std::mem::take(&mut self.effects);
        self.truncated = false;
        let budget = max_len.saturating_sub(exact_json_len(&self));
        self.effects = trim_effects(&effects, budget);
        self.truncated = true;
        self
    }
}

/// 完整回执紧凑 JSON 的最大字节数：单帧上限减去 `receipt_result` 回复与帧的包装。
///
/// 回执原样嵌套在帧中，包装的字节数与回执内容无关；按最长的 `request_id` 计算，
/// 使任一请求编号下的帧都不超限。
fn max_receipt_len() -> usize {
    let probe = Receipt {
        call_id: CallId {
            invocation_id: String::new(),
            ordinal: 0,
        },
        handle: String::new(),
        method: String::new(),
        catalog_digest: CatalogDigest::from_sha256_bytes([0; 32]),
        outcome: ReceiptOutcome::Cancelled,
        effects: Vec::new(),
        truncated: false,
    };
    let receipt_len = exact_json_len(&probe);
    let frame_len = exact_json_len(&Frame {
        request_id: u64::MAX,
        message: Response::ReceiptResult {
            lookup: ReceiptLookup::Settled { receipt: probe },
        },
    });
    MAX_FRAME_BYTES - (frame_len - receipt_len)
}

/// 随 `execute_result` 返回的紧凑回执摘要，紧凑 JSON 序列化不超过 16 KiB。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiptSummary {
    effects: Vec<EffectEntry>,
    truncated: bool,
}

#[derive(Serialize)]
struct ReceiptSummaryRef<'a> {
    effects: &'a [EffectEntry],
    truncated: bool,
}

#[derive(Serialize)]
struct ChangeView<'a> {
    target: &'a str,
    action: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff: Option<&'a str>,
    diff_truncated: bool,
    residue: Residue,
}

#[derive(Serialize)]
struct EffectEntryHeaderView<'a> {
    handle: &'a str,
    kind: EffectKind,
    changes: &'a [Change],
}

fn exact_json_len<T: Serialize>(value: &T) -> usize {
    json_len_within(value, usize::MAX)
        .expect("回执结构序列化不应失败")
        .expect("usize::MAX 不会超限")
}

fn strip_change_diff(change: &Change) -> Change {
    Change {
        target: change.target.clone(),
        action: change.action.clone(),
        diff: None,
        diff_truncated: change.diff_truncated || change.diff.is_some(),
        residue: change.residue,
    }
}

fn change_view_no_diff(change: &Change) -> ChangeView<'_> {
    ChangeView {
        target: &change.target,
        action: &change.action,
        diff: None,
        diff_truncated: change.diff_truncated || change.diff.is_some(),
        residue: change.residue,
    }
}

fn take_effects_no_diff_within(
    effects: &[EffectEntry],
    limit: usize,
) -> (Vec<EffectEntry>, usize, bool) {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for (e_idx, entry) in effects.iter().enumerate() {
        let e_sep = usize::from(e_idx > 0);
        let Some(remaining) = limit.checked_sub(used + e_sep) else {
            return (kept, used, true);
        };
        let header = EffectEntryHeaderView {
            handle: &entry.handle,
            kind: entry.kind,
            changes: &[],
        };
        let Some(header_len) = json_len_within(&header, remaining).expect("效果条目序列化不应失败")
        else {
            return (kept, used, true);
        };

        if entry.changes.is_empty() {
            kept.push(EffectEntry {
                handle: entry.handle.clone(),
                kind: entry.kind,
                changes: Vec::new(),
            });
            used += e_sep + header_len;
            continue;
        }

        let mut entry_len = header_len;
        let mut kept_changes = Vec::new();
        let mut change_dropped = false;
        for (c_idx, change) in entry.changes.iter().enumerate() {
            let c_sep = usize::from(c_idx > 0);
            let Some(c_rem) = limit.checked_sub(used + e_sep + entry_len + c_sep) else {
                change_dropped = true;
                break;
            };
            let view = change_view_no_diff(change);
            match json_len_within(&view, c_rem).expect("变更项序列化不应失败") {
                Some(c_len) => {
                    kept_changes.push(strip_change_diff(change));
                    entry_len += c_sep + c_len;
                }
                None => {
                    change_dropped = true;
                    break;
                }
            }
        }

        if kept_changes.is_empty() {
            return (kept, used, true);
        }
        kept.push(EffectEntry {
            handle: entry.handle.clone(),
            kind: entry.kind,
            changes: kept_changes,
        });
        used += e_sep + entry_len;
        if change_dropped {
            return (kept, used, true);
        }
    }
    (kept, used, false)
}

/// 返回单个字符在 `serde_json` 紧凑 JSON 字符串字面量中所占的 UTF-8 字节数。
const fn json_escaped_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// 尽可能把原 `diff` 完整或按 UTF-8 字符边界安全裁剪后填回已保留的 `effects` 中。
fn fill_diffs_within_budget(
    orig_effects: &[EffectEntry],
    kept_effects: &mut [EffectEntry],
    mut remaining: usize,
) {
    for (orig_entry, kept_entry) in orig_effects.iter().zip(kept_effects.iter_mut()) {
        for (orig_change, kept_change) in
            orig_entry.changes.iter().zip(kept_entry.changes.iter_mut())
        {
            let Some(orig_diff) = &orig_change.diff else {
                continue;
            };

            let without_diff_len = exact_json_len(kept_change);
            let full_view = ChangeView {
                target: &orig_change.target,
                action: &orig_change.action,
                diff: Some(orig_diff),
                diff_truncated: orig_change.diff_truncated,
                residue: orig_change.residue,
            };
            if let Some(full_len) =
                json_len_within(&full_view, without_diff_len + remaining).expect("序列化不应失败")
            {
                kept_change.diff = Some(orig_diff.clone());
                kept_change.diff_truncated = orig_change.diff_truncated;
                remaining = remaining + without_diff_len - full_len;
                continue;
            }

            let empty_diff_view = ChangeView {
                target: &orig_change.target,
                action: &orig_change.action,
                diff: Some(""),
                diff_truncated: true,
                residue: orig_change.residue,
            };
            let empty_diff_len = exact_json_len(&empty_diff_view);
            let overhead = empty_diff_len.saturating_sub(without_diff_len);
            if remaining <= overhead {
                return;
            }

            let max_escaped_bytes = remaining - overhead;
            let mut used_bytes = 0usize;
            let mut prefix_end = 0usize;
            for (idx, ch) in orig_diff.char_indices() {
                let cost = json_escaped_char_len(ch);
                if used_bytes + cost > max_escaped_bytes {
                    break;
                }
                used_bytes += cost;
                prefix_end = idx + ch.len_utf8();
            }
            if prefix_end == 0 {
                return;
            }

            // 以 serde_json 实际输出校验一遍，确保多字节与转义计算零偏差。
            while prefix_end > 0 {
                let candidate_view = ChangeView {
                    target: &orig_change.target,
                    action: &orig_change.action,
                    diff: Some(&orig_diff[..prefix_end]),
                    diff_truncated: true,
                    residue: orig_change.residue,
                };
                if json_len_within(&candidate_view, without_diff_len + remaining)
                    .expect("序列化不应失败")
                    .is_some()
                {
                    kept_change.diff = Some(orig_diff[..prefix_end].to_owned());
                    kept_change.diff_truncated = true;
                    break;
                }
                let prev_char_start = orig_diff[..prefix_end]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                prefix_end = prev_char_start;
            }
            return;
        }
    }
}

/// 先保留去掉差异的条目前缀。只有全部条目都放得下时，才按顺序填回差异。
fn trim_effects(effects: &[EffectEntry], budget: usize) -> Vec<EffectEntry> {
    let (mut kept, used, dropped) = take_effects_no_diff_within(effects, budget);
    if !dropped {
        fill_diffs_within_budget(effects, &mut kept, budget - used);
    }
    kept
}

impl ReceiptSummary {
    /// 从完整 [`Receipt`] 构造紧凑摘要，优先裁剪 `diff` 再裁剪摘要条目，确保紧凑 JSON 不超 16 KiB。
    pub fn from_receipt(receipt: &Receipt) -> Self {
        let lossless = ReceiptSummaryRef {
            effects: &receipt.effects,
            truncated: false,
        };
        if json_len_within(&lossless, MAX_RECEIPT_SUMMARY_BYTES)
            .expect("回执摘要序列化不应失败")
            .is_some()
        {
            return Self {
                effects: receipt.effects.clone(),
                truncated: false,
            };
        }

        // 按较长的 false 预留标记空间，避免仅靠改为 true 缩短一字节而谎报内容已裁剪。
        let skeleton_len = exact_json_len(&ReceiptSummaryRef {
            effects: &[],
            truncated: false,
        });
        let effects = trim_effects(&receipt.effects, MAX_RECEIPT_SUMMARY_BYTES - skeleton_len);
        Self {
            effects,
            truncated: true,
        }
    }

    pub fn effects(&self) -> &[EffectEntry] {
        &self.effects
    }

    /// 为 `true` 时表示摘要已裁剪，完整内容须以同一 `call_id` 调用 `receipt` 获取。
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
}

#[derive(Deserialize)]
struct RawReceiptSummary {
    effects: Vec<EffectEntry>,
    truncated: bool,
}

impl<'de> Deserialize<'de> for ReceiptSummary {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawReceiptSummary::deserialize(deserializer)?;
        let summary_ref = ReceiptSummaryRef {
            effects: &raw.effects,
            truncated: raw.truncated,
        };
        let within = json_len_within(&summary_ref, MAX_RECEIPT_SUMMARY_BYTES)
            .map_err(serde::de::Error::custom)?;
        if within.is_none() {
            return Err(serde::de::Error::custom(format_args!(
                "回执摘要紧凑 JSON 序列化超过上限 {MAX_RECEIPT_SUMMARY_BYTES} 字节"
            )));
        }
        Ok(Self {
            effects: raw.effects,
            truncated: raw.truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameError, wire_shape::fixtures::receipt, write_frame};

    fn with_diff(diff: String) -> Receipt {
        let mut r = receipt();
        r.effects[0].changes[0].diff = Some(diff);
        r
    }

    fn frame_len(receipt: &Receipt) -> Result<usize, FrameError> {
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &Frame {
                request_id: u64::MAX,
                message: Response::ReceiptResult {
                    lookup: ReceiptLookup::Settled {
                        receipt: receipt.clone(),
                    },
                },
            },
        )?;
        Ok(bytes.len() - 4)
    }

    #[test]
    fn residue_must_match_effect_and_describe_external_changes() {
        use EffectKind::{Emit, Exec, Write};
        use Residue::{External, InternalState, NotRetained, Regenerable};
        for (kind, allowed) in [
            (
                Write,
                &[Residue::None, NotRetained, Regenerable, InternalState][..],
            ),
            (Exec, &[InternalState, External]),
            (Emit, &[External]),
        ] {
            for residue in [
                Residue::None,
                NotRetained,
                Regenerable,
                InternalState,
                External,
            ] {
                let change = Change {
                    target: "service".into(),
                    action: "submit".into(),
                    diff: None,
                    diff_truncated: false,
                    residue,
                };
                let entry = EffectEntry::new("h", kind, vec![change]);
                assert_eq!(
                    entry.is_ok(),
                    allowed.contains(&residue),
                    "效果与残余组合 {kind:?}、{residue:?}"
                );
            }
        }
        for (target, action) in [("", "submit"), ("service", "")] {
            let entry = serde_json::json!({"handle":"net","kind":"Emit","changes":[{"target":target,"action":action,"residue":"External"}]});
            assert!(serde_json::from_value::<EffectEntry>(entry).is_err());
        }
    }

    #[test]
    fn summary_preserves_small_receipt_and_cuts_diff_on_character_boundary() {
        let small = receipt();
        let summary = ReceiptSummary::from_receipt(&small);
        assert!(!summary.is_truncated());
        assert_eq!(summary.effects(), small.effects);

        let diff = "中\"文\n😀".repeat(2000);
        let large = with_diff(diff.clone());
        let summary = ReceiptSummary::from_receipt(&large);
        assert!(summary.is_truncated());
        let change = &summary.effects()[0].changes()[0];
        let kept = change.diff.as_ref().unwrap();
        assert!(change.diff_truncated);
        assert!(!kept.is_empty() && kept.len() < diff.len() && diff.starts_with(kept));
        assert_eq!(large.effects[0].changes[0].diff.as_ref(), Some(&diff));
        assert!(exact_json_len(&summary) <= 16384);
    }

    #[test]
    fn summary_keeps_a_prefix_when_entries_alone_exceed_limit() {
        let mut r = receipt();
        let mut first = r.effects[0].changes[0].clone();
        first.diff = None;
        let changes: Vec<_> = (0..500)
            .map(|i| Change {
                target: format!("file_{i}.txt"),
                ..first.clone()
            })
            .collect();
        r.effects
            .push(EffectEntry::new("work", EffectKind::Write, changes.clone()).unwrap());
        r.effects.push(r.effects[0].clone());
        let summary = ReceiptSummary::from_receipt(&r);
        assert!(summary.is_truncated());
        assert_eq!(summary.effects().len(), 2);
        let stripped = &summary.effects()[0].changes()[0];
        assert!(stripped.diff.is_none() && stripped.diff_truncated);
        let kept = summary.effects()[1].changes();
        assert!(!kept.is_empty() && kept.len() < changes.len());
        assert_eq!(kept, &changes[..kept.len()]);
        assert!(exact_json_len(&summary) <= 16384);
    }

    #[test]
    fn summary_exact_limit_is_lossless_but_one_extra_byte_requires_trimming() {
        let size = 16384 - exact_json_len(&ReceiptSummary::from_receipt(&with_diff(String::new())));
        let exact = with_diff("x".repeat(size));
        let summary = ReceiptSummary::from_receipt(&exact);
        assert_eq!(exact_json_len(&summary), 16384);
        assert!(!summary.is_truncated());
        assert_eq!(summary.effects(), exact.effects);
        let over = with_diff("x".repeat(size + 1));
        let raw = serde_json::json!({"effects":over.effects,"truncated":false});
        assert_eq!(exact_json_len(&raw), 16385);
        assert!(serde_json::from_value::<ReceiptSummary>(raw).is_err());
        let trimmed = ReceiptSummary::from_receipt(&over);
        assert!(trimmed.is_truncated());
        assert!(trimmed.effects()[0].changes()[0].diff_truncated);
        assert_ne!(trimmed.effects(), over.effects);
        assert!(exact_json_len(&trimmed) <= 16384);
    }

    #[test]
    fn receipt_frame_limit_preserves_identity_and_outcome() {
        let size = 8 * 1024 * 1024 - frame_len(&with_diff(String::new())).unwrap();
        let exact = with_diff("x".repeat(size));
        assert_eq!(frame_len(&exact).unwrap(), 8 * 1024 * 1024);
        assert_eq!(exact.clone().truncate_to_frame(), exact);
        let over = with_diff("x".repeat(size + 1));
        assert!(matches!(
            frame_len(&over),
            Err(FrameError::FrameTooLarge { .. })
        ));
        let fitted = over.clone().truncate_to_frame();
        assert!(fitted.truncated);
        assert_eq!(fitted.call_id, over.call_id);
        assert_eq!(fitted.handle, over.handle);
        assert_eq!(fitted.method, over.method);
        assert_eq!(fitted.catalog_digest, over.catalog_digest);
        assert_eq!(fitted.outcome, over.outcome);
        assert!(fitted.effects[0].changes()[0].diff_truncated);
        assert!(frame_len(&fitted).unwrap() <= 8 * 1024 * 1024);
    }
}
