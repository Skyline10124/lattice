// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 节点名与套接字路径。

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};

use crate::ValidationError;

const MAX_NAME_LEN: usize = 32;

// 前一组来自 Starlark 词法器，后一组来自脚本全局环境。
const KEYWORDS: &[&str] = &[
    "and", "break", "continue", "def", "elif", "else", "for", "if", "in", "lambda", "load", "not",
    "or", "pass", "return", "as", "assert", "async", "await", "class", "del", "except", "finally",
    "from", "global", "import", "is", "nonlocal", "raise", "try", "while", "with", "yield",
];
const GLOBALS: &[&str] = &[
    "False",
    "None",
    "True",
    "abs",
    "all",
    "any",
    "bool",
    "bytes",
    "chr",
    "dict",
    "enumerate",
    "fail",
    "float",
    "hash",
    "int",
    "len",
    "list",
    "max",
    "min",
    "ord",
    "range",
    "repr",
    "reversed",
    "sorted",
    "str",
    "tuple",
    "zip",
    "json",
    "set",
    "struct",
    "map",
    "filter",
    "print",
    "regex",
    "sum",
    "text",
];

pub const RESERVED_NODE_NAMES: &[&str] = &{
    let mut names = [""; KEYWORDS.len() + GLOBALS.len()];
    let (keywords, globals) = names.split_at_mut(KEYWORDS.len());
    keywords.copy_from_slice(KEYWORDS);
    globals.copy_from_slice(GLOBALS);
    names
};

pub(super) fn is_keyword(name: &str) -> bool {
    KEYWORDS.contains(&name)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct NodeName(String);

impl NodeName {
    pub fn parse(name: &str) -> Result<Self, ValidationError> {
        if name.len() > MAX_NAME_LEN
            || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(ValidationError(format!(
                "节点名须以小写字母开头，仅含小写字母、数字或下划线，至多 {MAX_NAME_LEN} 个 ASCII 字符"
            )));
        }
        if RESERVED_NODE_NAMES.contains(&name) {
            return Err(ValidationError("节点名与关键字或内置名称重名".into()));
        }
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for NodeName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

pub const MAX_NODE_NAMES: usize = 16;

/// 校验整份名单，按名字升序返回。
pub fn parse_node_names<S: AsRef<str>>(names: &[S]) -> Result<Vec<NodeName>, ValidationError> {
    if names.len() > MAX_NODE_NAMES {
        return Err(ValidationError(format!(
            "CXP 节点名最多 {MAX_NODE_NAMES} 个，收到 {} 个",
            names.len()
        )));
    }
    let mut parsed = Vec::with_capacity(names.len());
    for name in names {
        let name = name.as_ref();
        parsed.push(
            NodeName::parse(name)
                .map_err(|e| ValidationError(format!("CXP 节点名 {name:?} 不合规则：{e}")))?,
        );
    }
    parsed.sort_unstable();
    if let Some(pair) = parsed.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(ValidationError(format!(
            "CXP 节点名 {:?} 重复",
            pair[0].as_str()
        )));
    }
    Ok(parsed)
}

pub fn node_socket_path(home: &Path, name: &NodeName) -> PathBuf {
    home.join(".lattice/nodes")
        .join(format!("{}.sock", name.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_sorted_and_validated_in_order() {
        let mut names: Vec<_> = (0..16).map(|i| format!("n{i:02}")).collect();
        let expected = names.clone();
        names.reverse();
        assert_eq!(
            parse_node_names(&names)
                .unwrap()
                .iter()
                .map(NodeName::as_str)
                .collect::<Vec<_>>(),
            expected
        );
        for (names, reason) in [
            (vec!["a", "a", "Bad"], r#""Bad" 不合规则"#),
            (vec!["a", "b", "a"], r#""a" 重复"#),
            (vec!["Bad"; 17], "最多 16 个，收到 17 个"),
        ] {
            assert!(
                parse_node_names(&names)
                    .unwrap_err()
                    .to_string()
                    .contains(reason)
            );
        }
    }

    #[test]
    fn node_names_and_socket_path() {
        for name in ["a", "notes_2", "abcdefghijklmnopqrstuvwxyz123456"] {
            let parsed = NodeName::parse(name).unwrap();
            assert_eq!(parsed.as_str(), name);
            assert_eq!(serde_json::to_value(parsed).unwrap(), name);
        }
        for name in [
            "",
            "abcdefghijklmnopqrstuvwxyz1234567",
            "1a",
            "_x",
            "aB",
            "a-b",
            "a.b",
            "a/b",
            "for",
            "json",
        ] {
            assert!(
                serde_json::from_value::<NodeName>(name.into()).is_err(),
                "应拒绝节点名 {name:?}"
            );
        }
        assert_eq!(
            node_socket_path(Path::new("/home/lin"), &NodeName::parse("notes").unwrap()),
            Path::new("/home/lin/.lattice/nodes/notes.sock")
        );
    }
}
