// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! `catalog_digest` 规范 JSON 编码与 SHA-256 摘要计算。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::environment::EnvironmentSummary;
use crate::{OpDecl, RecordDecl};

/// 目录规范摘要（SHA-256 小写 64 位十六进制字符串）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CatalogDigest(String);

/// 解析 [`CatalogDigest`] 的错误。
#[derive(Debug, PartialEq, Eq)]
pub enum CatalogDigestError {
    InvalidLength { actual: usize },
    InvalidHexChar { index: usize, ch: char },
}

impl fmt::Display for CatalogDigestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { actual } => {
                write!(
                    f,
                    "catalog_digest 长度应为 64 个十六进制字符，实际为 {actual}"
                )
            }
            Self::InvalidHexChar { index, ch } => {
                write!(
                    f,
                    "catalog_digest 第 {index} 位不是小写十六进制字符：{ch:?}"
                )
            }
        }
    }
}

impl std::error::Error for CatalogDigestError {}

impl CatalogDigest {
    /// 校验并解析 64 位小写十六进制 SHA-256 摘要字符串。
    pub fn parse(hex: impl AsRef<str>) -> Result<Self, CatalogDigestError> {
        let s = hex.as_ref();
        if s.len() != 64 {
            return Err(CatalogDigestError::InvalidLength { actual: s.len() });
        }
        for (index, ch) in s.char_indices() {
            if !matches!(ch, '0'..='9' | 'a'..='f') {
                return Err(CatalogDigestError::InvalidHexChar { index, ch });
            }
        }
        Ok(Self(s.to_owned()))
    }

    /// 由 32 字节 SHA-256 原始摘要编码为小写 64 位十六进制字符串。
    pub fn from_sha256_bytes(bytes: [u8; 32]) -> Self {
        let mut out = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        Self(out)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for CatalogDigest {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CatalogDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CatalogDigest {
    type Err = CatalogDigestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for CatalogDigest {
    type Error = CatalogDigestError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<String> for CatalogDigest {
    type Error = CatalogDigestError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl Serialize for CatalogDigest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for CatalogDigest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

/// 规范化所有对象键，数组顺序与声明一致。
pub fn catalog_digest(
    ops: &[OpDecl],
    records: &[RecordDecl],
    environment_summary: &EnvironmentSummary,
    authorization: &serde_json::Value,
) -> CatalogDigest {
    let mut catalog = serde_json::json!({
        "ops": ops, "records": records,
        "environment_summary": environment_summary, "authorization": authorization,
    });
    // 即使依赖图启用了 preserve_order，摘要也与键的插入顺序无关。
    catalog.sort_all_objects();
    let bytes = serde_json::to_vec(&catalog).expect("目录序列化不应失败");
    CatalogDigest::from_sha256_bytes(Sha256::digest(bytes).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DescribeOk, wire_shape::fixtures::description};
    use serde_json::{Value, json};

    #[test]
    fn pinned_canonical_json_and_object_key_order() {
        let canonical = r#"{"authorization":{"dirs":["work","src"],"write":true},"environment_summary":{"handles":[],"seams":[]},"ops":[],"records":[]}"#;
        let expected = "0e04ee0118a3de650096e18fade1e9d485d860a57ca00b50fa946f825516f48c";
        assert_eq!(
            CatalogDigest::from_sha256_bytes(Sha256::digest(canonical).into()).as_str(),
            expected
        );
        let env = EnvironmentSummary::new(vec![], vec![]).unwrap();
        for authorization in [
            json!({"write":true,"dirs":["work","src"]}),
            json!({"dirs":["work","src"],"write":true}),
        ] {
            assert_eq!(
                catalog_digest(&[], &[], &env, &authorization).as_str(),
                expected
            );
        }
        assert_ne!(
            catalog_digest(&[], &[], &env, &json!({"dirs":["src","work"],"write":true})).as_str(),
            expected
        );
    }

    fn digest(directory: &DescribeOk, auth: &Value) -> CatalogDigest {
        catalog_digest(
            directory.ops(),
            directory.records(),
            directory.environment_summary(),
            auth,
        )
    }

    #[test]
    fn only_declarations_environment_and_authorization_contribute() {
        let directory = description();
        let auth = json!({});
        let expected = digest(&directory, &auth);
        assert_eq!(&expected, directory.catalog_digest());
        assert_ne!(digest(&directory, &json!({"write":false})), expected);
        for (path, value, changes) in [
            ("/ops/0/docs", json!("写文件"), true),
            ("/records/0/docs", json!("文件属性"), true),
            (
                "/environment_summary/handles/0/path",
                json!("/home/lin/src"),
                true,
            ),
            ("/skills/0/description", json!("审查提交"), false),
            ("/private_paths/0", json!("/home/lin/.private"), false),
        ] {
            let mut raw = serde_json::to_value(&directory).unwrap();
            *raw.pointer_mut(path).unwrap() = value;
            let changed = serde_json::from_value(raw).unwrap();
            assert_eq!(
                digest(&changed, &auth) != expected,
                changes,
                "变更字段 {path}"
            );
        }
    }
}
