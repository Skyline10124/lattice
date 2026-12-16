// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! CXP 协议线上形状基线测试入口。
//!
//! - `gate`：确定性生成完整快照字节、逐字节比对、版本升级门禁及往返检查；
//! - `fixtures`：按领域组织的枚举穷尽片段、结构体 `full`/`minimal` 片段与内部一致场景帧。
//!
//! 夹具直接构造协议类型。默认测试下，
//! 字段顺序、标签、空值省略或版本字节的任何差异都直接失败；有意调整线上格式时，先递增
//! `CXP_VERSION`，再设置 `LATTICE_UPDATE_WIRE_SHAPE=1` 运行测试更新基线。

#[macro_use]
#[path = "../../../wire_shape.rs"]
mod gate;
pub(crate) mod fixtures;

use gate::CaseBook;

type Version = u32;
const PROTOCOL: &str = "CXP";
const VERSION_NAME: &str = "CXP_VERSION";
const VERSION: Version = crate::CXP_VERSION.as_u32();

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotDocument {
    #[serde(rename = "cxp_version")]
    version: Version,
    cases: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Deserialize)]
struct StoredVersionOnly {
    #[serde(rename = "cxp_version")]
    version: Version,
}

#[test]
fn cxp_wire_shape_matches_baseline() {
    let mut book = CaseBook::default();
    fixtures::register_all(&mut book);
    gate::check_or_update_snapshot(book);
}
