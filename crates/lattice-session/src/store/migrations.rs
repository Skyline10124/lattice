// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::collections::BTreeMap;

pub(super) const MIN_UPGRADE_VERSION: u32 = 11;

/// 转换只持有六张业务 JSON 表；图片字节由升级框架逐条改写版本头。
pub(super) struct JsonStoreSnapshot {
    pub sessions: BTreeMap<String, serde_json::Value>,
    pub session_settings: BTreeMap<String, serde_json::Value>,
    pub nodes: BTreeMap<Vec<u8>, serde_json::Value>,
    pub configs: BTreeMap<String, serde_json::Value>,
    pub turn_index: BTreeMap<String, serde_json::Value>,
    pub invocation_index: BTreeMap<String, serde_json::Value>,
}

pub(super) type MigrationFn = fn(&mut JsonStoreSnapshot) -> std::result::Result<(), String>;

// 当前保留起点即当前版本；首个生产条目随下一次升版登记。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "当前生产登记表为空，转换和硬切变体仅在测试中构造")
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

pub(super) const REGISTRY: &[VersionStep] = &[];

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
