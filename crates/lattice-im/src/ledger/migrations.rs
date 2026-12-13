// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! IM 台账格式版本转换登记表与连续转换链解析。

use lattice_ipc::{StoreHardCutInfo, StoreNoMigrationPathInfo, StoreNoMigrationReason};

use super::{LedgerError, LedgerWireReadV2};

/// IM 台账格式保留起点：从版本 `1` 起保留全部会话绑定与入站去重/恢复记录。
pub(super) const MIN_UPGRADE_VERSION: u32 = 1;

pub(super) type MigrationFn = fn(&mut serde_json::Value) -> Result<(), String>;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "当前生产登记表不含硬切变体，硬切仅在测试中构造")
)]
#[derive(Clone, Copy)]
pub(super) enum VersionTransition {
    Migrate(MigrationFn),
    HardCut { reason: &'static str },
}

#[derive(Clone, Copy)]
pub(super) struct VersionStep {
    pub from: u32,
    pub to: u32,
    pub transition: VersionTransition,
}

pub(super) const REGISTRY: &[VersionStep] = &[
    VersionStep {
        from: 1,
        to: 2,
        transition: VersionTransition::Migrate(migrate_v1_to_v2),
    },
    VersionStep {
        from: 2,
        to: 3,
        transition: VersionTransition::Migrate(migrate_v2_to_v3),
    },
];

pub(super) struct MigrationStep {
    pub to: u32,
    pub migrate: MigrationFn,
}

pub(super) enum Chain {
    Current,
    Migrate(Vec<MigrationStep>),
    HardCut(StoreHardCutInfo),
    NoMigrationPath(StoreNoMigrationPathInfo),
}

pub(super) fn resolve_chain(
    registry: &[VersionStep],
    min_version: u32,
    from_version: u32,
    target_version: u32,
) -> Result<Chain, LedgerError> {
    if from_version == target_version {
        return Ok(Chain::Current);
    }
    let reason = if from_version < min_version {
        Some(StoreNoMigrationReason::BelowRetentionFloor { min_version })
    } else if from_version > target_version {
        Some(StoreNoMigrationReason::NewerThanSupported)
    } else {
        None
    };
    if let Some(reason) = reason {
        return Ok(Chain::NoMigrationPath(StoreNoMigrationPathInfo {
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
            .ok_or(LedgerError::Corrupt("缺少连续的台账格式转换登记"))?;
        match step.transition {
            VersionTransition::Migrate(migrate) => chain.push(MigrationStep {
                to: step.to,
                migrate,
            }),
            VersionTransition::HardCut { reason } => {
                return Ok(Chain::HardCut(StoreHardCutInfo {
                    from_version,
                    to_version: target_version,
                    cut_version: step.to,
                    reason: reason.to_owned(),
                }));
            }
        }
    }
    Ok(Chain::Migrate(chain))
}

/// `v1 -> v2` 确定性格式转换：严格核验 `v1` 结构（仅允许 `registered`、`accepted`、`delivered`，拒绝 `merged`），
/// 完整保留全部 `bindings` 与 `inbound` 记录，并将顶层 `version` 升至 `2`。不做时间窗口清理。
fn migrate_v1_to_v2(value: &mut serde_json::Value) -> Result<(), String> {
    let Some(object) = value.as_object_mut() else {
        return Err("版本 1 台账顶层必须是 JSON 对象".into());
    };
    if object.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        return Err("版本 1 台账的 version 字段必须为 1".into());
    }
    let wire: LedgerWireReadV2 = serde_json::from_value(serde_json::Value::Object(object.clone()))
        .map_err(|_| "版本 1 台账字段或键约束校验失败".to_owned())?;
    debug_assert_eq!(wire.version, 1);
    let _ = wire.bindings.len();
    for raw in wire.inbound.into_values() {
        if raw.phase == "merged" {
            return Err("版本 1 台账不支持 merged 相位".into());
        }
        raw.into_record().map_err(|err| err.to_string())?;
    }
    object.insert("version".to_owned(), serde_json::Value::from(2u32));
    Ok(())
}

/// `v2 -> v3` 确定性格式转换：严格核验 `v2` 结构（拒绝预先存在的未知字段如 `timezones`），
/// 完整保留全部 `bindings` 与 `inbound` 记录，补入空 `timezones` 映射并将顶层 `version` 升至 `3`。
fn migrate_v2_to_v3(value: &mut serde_json::Value) -> Result<(), String> {
    let Some(object) = value.as_object_mut() else {
        return Err("版本 2 台账顶层必须是 JSON 对象".into());
    };
    if object.get("version").and_then(serde_json::Value::as_u64) != Some(2) {
        return Err("版本 2 台账的 version 字段必须为 2".into());
    }
    let wire: LedgerWireReadV2 = serde_json::from_value(serde_json::Value::Object(object.clone()))
        .map_err(|_| "版本 2 台账字段或键约束校验失败".to_owned())?;
    debug_assert_eq!(wire.version, 2);
    for raw in wire.inbound.into_values() {
        raw.into_record().map_err(|err| err.to_string())?;
    }
    object.insert(
        "timezones".to_owned(),
        serde_json::Value::Object(serde_json::Map::new()),
    );
    object.insert("version".to_owned(), serde_json::Value::from(3u32));
    Ok(())
}
