// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Local IPC 协议线上形状基线测试入口。
//!
//! - `gate`：确定性生成完整快照字节、逐字节比对、版本升级门禁及往返检查；
//! - `fixtures`：按领域组织的 enum 穷尽片段、结构体 `full`/`minimal` 片段与内部一致场景帧。
//!
//! 夹具直接构造 `lattice-ipc`、会话与对话类型，不调用后台转换函数生成输入。默认测试下，
//! 字段顺序、标签、空值省略或版本字节的任何差异都直接失败；有意调整线上格式时，先递增
//! `PROTOCOL_VERSION`，再设置 `LATTICE_UPDATE_WIRE_SHAPE=1` 运行测试更新基线。

#[macro_use]
#[path = "../../../wire_shape.rs"]
mod gate;
mod fixtures;

use gate::CaseBook;

type Version = u8;
const PROTOCOL: &str = "Local IPC";
const VERSION_NAME: &str = "PROTOCOL_VERSION";
const VERSION: Version = crate::ipc::PROTOCOL_VERSION;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotDocument {
    #[serde(rename = "protocol_version")]
    version: Version,
    cases: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Deserialize)]
struct StoredVersionOnly {
    #[serde(rename = "protocol_version")]
    version: Version,
}

#[test]
fn local_ipc_wire_shape_matches_v78_baseline() {
    let mut book = CaseBook::default();
    fixtures::register_all(&mut book);
    gate::check_or_update_snapshot(book);
}
