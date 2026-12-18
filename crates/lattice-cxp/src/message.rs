// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 五种协议请求、回复、操作目录、结局与错误码定义。

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::digest::CatalogDigest;
use crate::environment::{EnvironmentSummary, valid_path};
use crate::frame::{MAX_FRAME_BYTES, json_len_within};
use crate::receipt::{MAX_RECEIPT_SUMMARY_BYTES, Receipt, ReceiptSummary};
use crate::{
    OpDecl, RecordDecl, ReturnType, SkillEntry, Ty, ValidationError, is_starlark_identifier,
};

pub const CXP_VERSION: ProtocolVersion = ProtocolVersion(2);
const MAX_SKILLS_BYTES: usize = 16 * 1024;
/// 按最长请求编号预留成功回复的固定包装。
const SUCCESS_FRAME_OVERHEAD: u64 = 132;
pub const MAX_OUTPUT_LIMIT: u64 =
    MAX_FRAME_BYTES as u64 - MAX_RECEIPT_SUMMARY_BYTES as u64 - SUCCESS_FRAME_OVERHEAD;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CallId {
    pub invocation_id: String,
    pub ordinal: u32,
}

/// 协议版本号（u32 整数标识；列表可携带未知版本用于 `hello` 协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProtocolVersion(pub u32);

impl ProtocolVersion {
    /// 用整数构造协议版本号。
    pub const fn new(version: u32) -> Self {
        Self(version)
    }

    /// 返回底层整数版本号。
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for ProtocolVersion {
    fn from(version: u32) -> Self {
        Self(version)
    }
}

impl From<ProtocolVersion> for u32 {
    fn from(version: ProtocolVersion) -> Self {
        version.0
    }
}

/// 节点在 `hello_ok` 中声明的协议能力参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// 预算耗尽、收到 `cancel` 或断连后节点结算调用记录的宽限毫秒数。
    pub settle_grace_ms: u64,
    /// 已结算调用的完整回执明细保留毫秒数。
    pub receipt_retention_ms: u64,
}

/// 开放节点错误码与错误说明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolError {
    pub code: String,
    pub message: String,
}

impl ToolError {
    /// 创建工具错误。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 节点在 `execute` 受理检查阶段的拒绝码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RejectCode {
    DuplicateInvocation,
    CatalogMismatch,
    InvalidRequest,
}

impl RejectCode {
    /// 返回与协议字段一致的错误码字符串，便于调用方把非重复拒绝映射为 [`ToolError`]。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DuplicateInvocation => "DuplicateInvocation",
            Self::CatalogMismatch => "CatalogMismatch",
            Self::InvalidRequest => "InvalidRequest",
        }
    }
}

/// 五种标准执行结局种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutcomeKind {
    Succeeded,
    Failed,
    Cancelled,
    Deadline,
    Indeterminate,
}

/// `execute_result` 携带的执行结局与回执摘要。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ExecuteOutcome {
    Succeeded {
        content: serde_json::Value,
        receipt_summary: ReceiptSummary,
    },
    Failed {
        error: ToolError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_summary: Option<ReceiptSummary>,
    },
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_summary: Option<ReceiptSummary>,
    },
    Deadline {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_summary: Option<ReceiptSummary>,
    },
    Indeterminate {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_summary: Option<ReceiptSummary>,
    },
}

impl ExecuteOutcome {
    /// 推导该结局对应的 [`OutcomeKind`]。
    pub const fn kind(&self) -> OutcomeKind {
        match self {
            Self::Succeeded { .. } => OutcomeKind::Succeeded,
            Self::Failed { .. } => OutcomeKind::Failed,
            Self::Cancelled { .. } => OutcomeKind::Cancelled,
            Self::Deadline { .. } => OutcomeKind::Deadline,
            Self::Indeterminate { .. } => OutcomeKind::Indeterminate,
        }
    }
}

/// `receipt` 操作返回的调用记录查询结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ReceiptLookup {
    NeverExecuted,
    Pending,
    Settled { receipt: Receipt },
    Expired { outcome: OutcomeKind },
}

/// 调用方发往节点的五种协议请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        supported_versions: Vec<ProtocolVersion>,
    },
    Describe,
    Execute {
        call_id: CallId,
        catalog_digest: CatalogDigest,
        handle: String,
        method: String,
        arguments: serde_json::Value,
        remaining_ms: u64,
        output_limit: u64,
    },
    Cancel {
        call_id: CallId,
    },
    Receipt {
        call_id: CallId,
    },
}

/// 节点返回调用方的协议回复。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    HelloOk {
        version: ProtocolVersion,
        node_id: String,
        capabilities: Capabilities,
    },
    HelloUnsupported {
        supported_versions: Vec<ProtocolVersion>,
    },
    DescribeOk(DescribeOk),
    ExecuteResult {
        outcome: ExecuteOutcome,
    },
    Rejected {
        code: RejectCode,
        message: String,
    },
    CancelOk,
    ReceiptResult {
        lookup: ReceiptLookup,
    },
}

/// 已核对形状的节点目录。摘要与环境简述在各自的类型边界校验。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DescribeOk {
    #[serde(flatten)]
    catalog: Catalog,
    skills: Vec<SkillEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Catalog {
    catalog_digest: CatalogDigest,
    environment_summary: EnvironmentSummary,
    private_paths: Vec<PathBuf>,
    ops: Vec<OpDecl>,
    records: Vec<RecordDecl>,
}

fn check_identifier(name: &str) -> Result<(), ValidationError> {
    if !is_starlark_identifier(name) {
        return Err(ValidationError(format!("声明中的标识符不合法：{name}")));
    }
    Ok(())
}

fn add_name<'a>(names: &mut BTreeSet<&'a str>, name: &'a str) -> Result<(), ValidationError> {
    check_identifier(name)?;
    if !names.insert(name) {
        return Err(ValidationError(format!("声明中的名称重复：{name}")));
    }
    Ok(())
}

fn check_type(mut ty: &Ty, records: &BTreeSet<&str>) -> Result<(), ValidationError> {
    while let Ty::Option(inner) | Ty::List(inner) = ty {
        ty = inner;
    }
    if let Ty::Record(name) = ty
        && !records.contains(name.as_str())
    {
        return Err(ValidationError(format!("引用的记录不存在：{name}")));
    }
    Ok(())
}

impl DescribeOk {
    pub fn new(
        catalog_digest: CatalogDigest,
        environment_summary: EnvironmentSummary,
        private_paths: Vec<PathBuf>,
        ops: Vec<OpDecl>,
        records: Vec<RecordDecl>,
        skills: Vec<SkillEntry>,
    ) -> Result<Self, ValidationError> {
        for path in &private_paths {
            if !valid_path(path) {
                return Err(ValidationError(format!(
                    "私有路径不合法：{}",
                    path.display()
                )));
            }
        }

        // 先收集全部记录名，允许向后引用。
        let mut names = BTreeSet::new();
        for record in &records {
            add_name(&mut names, &record.name)?;
        }
        for record in &records {
            let mut fields = BTreeSet::new();
            for field in &record.fields {
                add_name(&mut fields, &field.name)?;
                check_type(&field.ty, &names)?;
            }
        }

        let mut methods = BTreeSet::new();
        for op in &ops {
            check_identifier(&op.handle_kind)?;
            check_identifier(&op.method)?;
            if !methods.insert((&op.handle_kind, &op.method)) {
                return Err(ValidationError(format!(
                    "操作重复：{}.{}",
                    op.handle_kind, op.method
                )));
            }
            let mut params = BTreeSet::new();
            for param in &op.params {
                add_name(&mut params, &param.name)?;
                check_type(&param.ty, &names)?;
            }
            match &op.returns {
                ReturnType::Direct(ty) | ReturnType::Result { ok: Some(ty) } => {
                    check_type(ty, &names)?
                }
                ReturnType::Unit | ReturnType::Result { ok: None } => {}
            }
        }
        if json_len_within(&skills, MAX_SKILLS_BYTES)
            .map_err(|err| ValidationError(format!("技能索引序列化失败：{err}")))?
            .is_none()
        {
            return Err(ValidationError(format!(
                "技能索引超过 {MAX_SKILLS_BYTES} 字节"
            )));
        }
        for skill in &skills {
            if !environment_summary
                .handles()
                .iter()
                .any(|h| h.name == skill.handle)
            {
                return Err(ValidationError(format!(
                    "技能引用的句柄不存在：{}",
                    skill.handle
                )));
            }
        }
        Ok(Self {
            catalog: Catalog {
                catalog_digest,
                environment_summary,
                private_paths,
                ops,
                records,
            },
            skills,
        })
    }

    /// 节点借用静态目录和本次索引发送 `describe_ok`。完整索引由接收端解码时校验。
    pub fn response_with_skills<'a>(&'a self, skills: &'a [SkillEntry]) -> impl Serialize + 'a {
        #[derive(Serialize)]
        #[serde(tag = "type", rename = "describe_ok")]
        struct Reply<'a> {
            #[serde(flatten)]
            catalog: &'a Catalog,
            skills: &'a [SkillEntry],
        }
        Reply {
            catalog: &self.catalog,
            skills,
        }
    }

    pub fn catalog_digest(&self) -> &CatalogDigest {
        &self.catalog.catalog_digest
    }

    pub fn environment_summary(&self) -> &EnvironmentSummary {
        &self.catalog.environment_summary
    }

    pub fn private_paths(&self) -> &[PathBuf] {
        &self.catalog.private_paths
    }

    pub fn ops(&self) -> &[OpDecl] {
        &self.catalog.ops
    }

    pub fn records(&self) -> &[RecordDecl] {
        &self.catalog.records
    }

    pub fn skills(&self) -> &[SkillEntry] {
        &self.skills
    }
}

impl<'de> Deserialize<'de> for DescribeOk {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(flatten)]
            catalog: Catalog,
            skills: Vec<SkillEntry>,
        }
        let Raw { catalog, skills } = Raw::deserialize(deserializer)?;
        Self::new(
            catalog.catalog_digest,
            catalog.environment_summary,
            catalog.private_paths,
            catalog.ops,
            catalog.records,
            skills,
        )
        .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Frame, FrameError,
        wire_shape::fixtures::{description, receipt},
        write_frame,
    };
    use serde_json::{Value, json};

    fn describe() -> Value {
        serde_json::to_value(Response::DescribeOk(description())).unwrap()
    }

    #[test]
    fn live_skills_replace_only_the_index_and_are_checked_on_decode() {
        let base = description();
        let reply = |skills: &[SkillEntry]| {
            let mut bytes = Vec::new();
            write_frame(
                &mut bytes,
                &Frame {
                    request_id: 2,
                    message: base.response_with_skills(skills),
                },
            )
            .unwrap();
            bytes
        };
        let mut live = base.skills()[0].clone();
        live.description = "实时说明".into();
        let bytes = reply(std::slice::from_ref(&live));
        let frame = crate::read_frame::<_, Response>(&mut &bytes[..])
            .unwrap()
            .unwrap();
        let Response::DescribeOk(updated) = frame.message else {
            panic!("应返回操作目录");
        };
        assert_eq!(updated.catalog_digest(), base.catalog_digest());
        assert_eq!(updated.skills()[0].description, "实时说明");
        assert_eq!(base.skills()[0].description, "审查代码");

        live.description = "文".repeat(1024);
        let bytes = reply(&vec![live; 6]);
        let raw = crate::read_frame::<_, Value>(&mut &bytes[..])
            .unwrap()
            .unwrap();
        assert_eq!(raw.message["skills"].as_array().unwrap().len(), 6);
        let err = crate::read_frame::<_, Response>(&mut &bytes[..]).unwrap_err();
        assert!(err.to_string().contains("16384"), "{err}");
    }

    #[test]
    fn describe_validates_directory_on_decode() {
        let Response::DescribeOk(ok) = serde_json::from_value(describe()).unwrap() else {
            panic!("应返回操作目录")
        };
        assert_eq!(
            ok.environment_summary().handles()[0].path.as_deref(),
            Some(std::path::Path::new("/home/lin/project"))
        );
        assert_eq!(ok.ops()[0].method, "write");
        assert_eq!(ok.records()[0].name, "Entry");
        assert_eq!(ok.skills()[0].path, "review/SKILL.md");

        let base = describe();
        let handles = &base["environment_summary"]["handles"];
        let record = &base["records"][0];
        let op = &base["ops"][0];
        for (path, value) in [
            ("/environment_summary/handles/0/name", json!("")),
            (
                "/environment_summary/handles",
                json!([handles[0], handles[1], handles[0]]),
            ),
            (
                "/environment_summary/handles",
                json!([handles[0], handles[1], {
                    "name": "bad-name", "kind": "ReadDir", "effects": [], "modes": [], "attributes": {}
                }]),
            ),
            ("/environment_summary/handles/0/kind", json!("if")),
            ("/environment_summary/handles/0/path", json!("relative")),
            ("/environment_summary/handles/0/path", json!("/a/./b")),
            ("/environment_summary/handles/0/path", json!("/a/../b")),
            ("/environment_summary/handles/0/effects/0", json!("Read")),
            ("/environment_summary/handles/0/modes/0", json!("Write")),
            ("/environment_summary/seams/0/direction", json!("Other")),
            ("/environment_summary/seams/0/policy", json!("Other")),
            ("/environment_summary/seams/0/from", json!("missing")),
            ("/environment_summary/seams/0/to", json!("missing")),
            ("/private_paths/0", json!("relative")),
            ("/private_paths/0", json!("/a/.")),
            ("/private_paths/0", json!("/a/../b")),
            ("/records", json!([record, record])),
            ("/records", json!([record,{"name":"1bad","fields":[]}])),
            ("/records/0/fields/0/name", json!("class")),
            (
                "/records/0/fields",
                json!([record["fields"][0], record["fields"][0]]),
            ),
            (
                "/records/0/fields/0/ty",
                json!({"List":{"Record":"Missing"}}),
            ),
            ("/ops/0/handle_kind", json!("bad-kind")),
            ("/ops/0/method", json!("中文")),
            ("/ops", json!([op, op])),
            ("/ops/0/params/0/name", json!("1path")),
            ("/ops/0/params/1/name", json!("path")),
            (
                "/ops/0/params/0/ty",
                json!({"Option":{"List":{"Record":"Missing"}}}),
            ),
            ("/ops/0/returns", json!({"Direct":{"Record":"Missing"}})),
            (
                "/ops/0/returns",
                json!({"Result":{"ok":{"Record":"Missing"}}}),
            ),
            ("/skills/0/handle", json!("missing")),
            ("/catalog_digest", json!("0".repeat(63))),
            ("/catalog_digest", json!("A".repeat(64))),
        ] {
            let mut raw = base.clone();
            *raw.pointer_mut(path).unwrap() = value;
            assert!(
                serde_json::from_value::<Response>(raw).is_err(),
                "应拒绝 {path} 的非法值"
            );
        }
    }

    #[test]
    fn compact_directory_limits_reject_one_extra_byte() {
        for (key, path, limit) in [
            (
                "environment_summary",
                "/environment_summary/handles/0/attributes/encoding",
                4096,
            ),
            ("skills", "/skills/0/description", 16384),
        ] {
            let mut raw = describe();
            *raw.pointer_mut(path).unwrap() = json!("");
            let len = limit - serde_json::to_vec(&raw[key]).unwrap().len();
            *raw.pointer_mut(path).unwrap() = json!("x".repeat(len));
            assert_eq!(serde_json::to_vec(&raw[key]).unwrap().len(), limit);
            serde_json::from_value::<Response>(raw.clone()).unwrap();
            *raw.pointer_mut(path).unwrap() = json!("x".repeat(len + 1));
            assert!(
                serde_json::from_value::<Response>(raw).is_err(),
                "应拒绝超限的 {key}"
            );
        }
    }

    #[test]
    fn largest_success_exactly_fills_frame() {
        let mut raw = serde_json::to_value(ReceiptSummary::from_receipt(&receipt())).unwrap();
        raw["effects"][0]["changes"][0]["diff"] = json!("");
        let diff_len = 16384 - serde_json::to_vec(&raw).unwrap().len();
        raw["effects"][0]["changes"][0]["diff"] = json!("x".repeat(diff_len));
        let summary: ReceiptSummary = serde_json::from_value(raw).unwrap();
        assert_eq!(serde_json::to_vec(&summary).unwrap().len(), 16384);
        assert_eq!(MAX_OUTPUT_LIMIT, 8_372_092);
        let response = |size: usize| Frame {
            request_id: u64::MAX,
            message: Response::ExecuteResult {
                outcome: ExecuteOutcome::Succeeded {
                    content: Value::String("x".repeat(size - 2)),
                    receipt_summary: summary.clone(),
                },
            },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response(MAX_OUTPUT_LIMIT as usize)).unwrap();
        assert_eq!(bytes.len() - 4, 8 * 1024 * 1024);
        assert!(matches!(
            write_frame(&mut bytes, &response(MAX_OUTPUT_LIMIT as usize + 1)),
            Err(FrameError::FrameTooLarge { .. })
        ));
    }
}
