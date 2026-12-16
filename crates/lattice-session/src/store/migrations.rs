// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::BTreeMap;

pub(super) const MIN_UPGRADE_VERSION: u32 = 11;

/// 转换持有各张规范 JSON 表；图片原始字节由升级框架逐条改写版本头。
pub(super) struct JsonStoreSnapshot {
    pub sessions: BTreeMap<String, serde_json::Value>,
    pub session_settings: BTreeMap<String, serde_json::Value>,
    pub nodes: BTreeMap<Vec<u8>, serde_json::Value>,
    pub subcalls: BTreeMap<Vec<u8>, serde_json::Value>,
    pub configs: BTreeMap<String, serde_json::Value>,
    pub turn_index: BTreeMap<String, serde_json::Value>,
    pub invocation_index: BTreeMap<String, serde_json::Value>,
    pub blob_meta: BTreeMap<String, serde_json::Value>,
}

pub(super) type MigrationFn =
    fn(&mut JsonStoreSnapshot, &upgrade::MigrationContext<'_>) -> std::result::Result<(), String>;

#[derive(Clone, Copy)]
pub(super) enum VersionTransition {
    Migrate(MigrationFn),
    #[cfg_attr(not(test), expect(dead_code, reason = "当前生产转换链尚无硬切"))]
    HardCut {
        reason: &'static str,
    },
}

#[derive(Clone, Copy)]
pub(super) struct VersionStep {
    pub from: u32,
    pub to: u32,
    pub transition: VersionTransition,
}

pub(super) const REGISTRY: &[VersionStep] = &[
    VersionStep {
        from: 11,
        to: 12,
        transition: VersionTransition::Migrate(migrate_v11_to_v12),
    },
    VersionStep {
        from: 12,
        to: 13,
        transition: VersionTransition::Migrate(migrate_v12_to_v13),
    },
    VersionStep {
        from: 13,
        to: 14,
        transition: VersionTransition::Migrate(migrate_v13_to_v14),
    },
    VersionStep {
        from: 14,
        to: 15,
        transition: VersionTransition::Migrate(migrate_v14_to_v15),
    },
    VersionStep {
        from: 15,
        to: 16,
        transition: VersionTransition::Migrate(migrate_v15_to_v16),
    },
    VersionStep {
        from: 16,
        to: 17,
        transition: VersionTransition::Migrate(migrate_v16_to_v17),
    },
];

fn migrate_v11_to_v12(
    snapshot: &mut JsonStoreSnapshot,
    _ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    for node in snapshot.nodes.values_mut() {
        let node = node.as_object_mut().ok_or("nodes 记录不是 JSON 对象")?;
        match node.get("kind").and_then(serde_json::Value::as_str) {
            Some("root" | "input" | "context_op") => continue,
            Some("step") => {}
            _ => return Err("nodes 记录的 kind 标签无效".into()),
        }
        let attempts = node
            .get_mut("attempts")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or("step 节点缺少 attempts 数组")?;
        for attempt in attempts {
            let attempt = attempt.as_object_mut().ok_or("step 尝试不是 JSON 对象")?;
            let progress = attempt
                .get_mut("progress")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or("step 尝试缺少 progress 对象")?;
            match progress.get("progress").and_then(serde_json::Value::as_str) {
                Some("sent") => continue,
                Some("ended") => {}
                _ => return Err("step 尝试的 progress 标签无效".into()),
            }
            let end = progress
                .get_mut("end")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or("ended 尝试缺少 end 对象")?;
            match end.get("end").and_then(serde_json::Value::as_str) {
                Some("completed") => {
                    if end.len() != 1 {
                        return Err("v11 completed 尝试包含未知字段".into());
                    }
                    end.insert("finish_reason".into(), serde_json::Value::Null);
                }
                Some("stopped") => {}
                _ => return Err("ended 尝试的 end 标签无效".into()),
            }
        }
    }
    Ok(())
}

fn migrate_v12_to_v13(
    snapshot: &mut JsonStoreSnapshot,
    ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    snapshot.blob_meta = ctx.scan_blobs_meta()?;
    Ok(())
}

/// `v13 -> v14`：核验既有 `nodes` 记录结构，旧版 `input` 节点不含历史时区快照，保持省略（读取时按无时区的 UTC `Z` 投影）。
fn migrate_v13_to_v14(
    snapshot: &mut JsonStoreSnapshot,
    _ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    for node in snapshot.nodes.values_mut() {
        let node = node.as_object_mut().ok_or("nodes 记录不是 JSON 对象")?;
        match node.get("kind").and_then(serde_json::Value::as_str) {
            Some("root" | "context_op" | "step") => continue,
            Some("input") => {}
            _ => return Err("nodes 记录的 kind 标签无效".into()),
        }
        if node.contains_key("timezone") {
            return Err("v13 input 节点包含未知字段 timezone".into());
        }
    }
    Ok(())
}

/// `v14 -> v15`：旧版停止尝试没有保存部分正文，显式补为 null。
fn migrate_v14_to_v15(
    snapshot: &mut JsonStoreSnapshot,
    _ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    for node in snapshot.nodes.values_mut() {
        let node = node.as_object_mut().ok_or("nodes 记录不是 JSON 对象")?;
        match node.get("kind").and_then(serde_json::Value::as_str) {
            Some("root" | "input" | "context_op") => continue,
            Some("step") => {}
            _ => return Err("nodes 记录的 kind 标签无效".into()),
        }
        let attempts = node
            .get_mut("attempts")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or("step 节点缺少 attempts 数组")?;
        for attempt in attempts {
            let attempt = attempt.as_object_mut().ok_or("step 尝试不是 JSON 对象")?;
            let progress = attempt
                .get_mut("progress")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or("step 尝试缺少 progress 对象")?;
            match progress.get("progress").and_then(serde_json::Value::as_str) {
                Some("sent") => continue,
                Some("ended") => {}
                _ => return Err("step 尝试的 progress 标签无效".into()),
            }
            let end = progress
                .get_mut("end")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or("ended 尝试缺少 end 对象")?;
            match end.get("end").and_then(serde_json::Value::as_str) {
                Some("completed") => {}
                Some("stopped") => {
                    if !end.contains_key("cause") {
                        return Err("v14 stopped 尝试缺少 cause 字段".into());
                    }
                    if end.len() != 2 {
                        return Err("v14 stopped 尝试包含未知字段".into());
                    }
                    end.insert("partial_text".into(), serde_json::Value::Null);
                }
                _ => return Err("ended 尝试的 end 标签无效".into()),
            }
        }
    }
    Ok(())
}

/// 旧槽位没有子调用，取消由不确定原因转为独立结局。
fn migrate_v15_to_v16(
    snapshot: &mut JsonStoreSnapshot,
    _ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    use serde_json::{Value, json};
    for settings in snapshot.session_settings.values_mut() {
        let settings = settings.as_object_mut().ok_or("会话设置不是对象")?;
        if settings.insert("node_names".into(), json!([])).is_some() {
            return Err("旧会话设置含有 node_names 字段".into());
        }
    }
    for node in snapshot.nodes.values_mut() {
        match node.get("kind").and_then(Value::as_str) {
            Some("root" | "input" | "context_op") => continue,
            Some("step") => {}
            _ => return Err("节点的 kind 标签无效".into()),
        }
        let slots = node
            .get_mut("slots")
            .and_then(Value::as_array_mut)
            .ok_or("步骤缺少 slots 数组")?;
        for slot in slots {
            let slot = slot.as_object_mut().ok_or("调用槽位不是对象")?;
            if slot.insert("subcalls".into(), json!([])).is_some() {
                return Err("旧槽位含有 subcalls 字段".into());
            }
            let progress = slot
                .get_mut("progress")
                .and_then(Value::as_object_mut)
                .ok_or("槽位缺少 progress 对象")?;
            match progress.get("progress").and_then(Value::as_str) {
                Some("registered" | "started") => continue,
                Some("terminal") => {}
                _ => return Err("槽位的 progress 标签无效".into()),
            }
            let payload = progress
                .get_mut("result")
                .and_then(|result| result.get_mut("payload"))
                .ok_or("槽位终态缺少结果载荷")?;
            match payload.get("outcome").and_then(Value::as_str) {
                Some("succeeded" | "failed") => {}
                Some("indeterminate")
                    if *payload == json!({"outcome":"indeterminate","payload":"cancelled"}) =>
                {
                    *payload = json!({"outcome":"cancelled"});
                }
                Some("indeterminate") if payload["payload"] == "reported" => {}
                _ => return Err("旧槽位终态的结局无效".into()),
            }
        }
    }
    Ok(())
}

/// 移出槽位内的子调用。先核对原顺序，避免按键排序意外修复损坏的序号。
pub(super) fn migrate_v16_to_v17(
    snapshot: &mut JsonStoreSnapshot,
    _ctx: &upgrade::MigrationContext<'_>,
) -> std::result::Result<(), String> {
    use serde_json::Value;
    for node in snapshot.nodes.values_mut() {
        if node["kind"] != "step" {
            continue;
        }
        for slot in node
            .get_mut("slots")
            .and_then(Value::as_array_mut)
            .ok_or("步骤缺少 slots 数组")?
        {
            let id = slot["binding"]["invocation_id"]
                .as_str()
                .ok_or("槽位缺少调用标识")?;
            let id = lattice_conversation::InvocationId::parse(id).map_err(|_| "调用标识无效")?;
            let Some(Value::Array(records)) =
                slot.as_object_mut().and_then(|s| s.remove("subcalls"))
            else {
                return Err("槽位缺少子调用数组".into());
            };
            for (index, record) in records.into_iter().enumerate() {
                let ordinal = u32::try_from(index).map_err(|_| "子调用序号溢出")?;
                if record["ordinal"] != ordinal {
                    return Err("子调用序号不连续".into());
                }
                if snapshot
                    .subcalls
                    .insert(subcalls::key(id, ordinal), record)
                    .is_some()
                {
                    return Err("子调用键重复".into());
                }
            }
        }
    }
    Ok(())
}

pub(super) struct MigrationStep {
    pub to: u32,
    pub migrate: MigrationFn,
}

pub(super) enum Chain {
    Current,
    Migrate(Vec<MigrationStep>),
    HardCut(HardCutInfo),
    NoMigrationPath(NoMigrationPathInfo),
}

pub(super) fn resolve_chain(
    registry: &[VersionStep],
    min_version: u32,
    from_version: u32,
    target_version: u32,
) -> Result<Chain> {
    if from_version == target_version {
        return Ok(Chain::Current);
    }
    let reason = if from_version < min_version {
        Some(NoMigrationReason::BelowRetentionFloor { min_version })
    } else if from_version > target_version {
        Some(NoMigrationReason::NewerThanSupported)
    } else {
        None
    };
    if let Some(reason) = reason {
        return Ok(Chain::NoMigrationPath(NoMigrationPathInfo {
            found_version: from_version,
            supported_version: target_version,
            reason,
        }));
    }
    let mut chain = Vec::new();
    for from in from_version..target_version {
        let step = registry
            .iter()
            .find(|step| step.from == from && step.to == from + 1)
            .ok_or_else(|| corrupt("migrations", &from.to_string(), "缺少连续的格式转换登记"))?;
        match step.transition {
            VersionTransition::Migrate(migrate) => chain.push(MigrationStep {
                to: step.to,
                migrate,
            }),
            VersionTransition::HardCut { reason } => {
                return Ok(Chain::HardCut(HardCutInfo {
                    from_version,
                    to_version: target_version,
                    cut_version: step.to,
                    reason,
                }));
            }
        }
    }
    Ok(Chain::Migrate(chain))
}
