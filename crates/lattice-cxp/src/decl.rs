// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 操作与记录的声明、技能索引和标识符规则。

use crate::EffectKind;
use serde::{Deserialize, Serialize};

/// 可在操作参数、记录字段或返回成功值中出现的数据类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ty {
    Bool,
    String,
    Int,
    Float,
    Option(Box<Ty>),
    List(Box<Ty>),
    Record(String),
}

/// 操作函数的返回类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReturnType {
    Unit,
    Direct(Ty),
    Result { ok: Option<Ty> },
}

/// 操作形参声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamDecl {
    pub name: String,
    pub ty: Ty,
}

/// 记录的字段声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDecl {
    pub name: String,
    pub ty: Ty,
    pub docs: Option<String>,
}

/// 记录类型声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordDecl {
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub docs: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpDecl {
    pub handle_kind: String,
    pub method: String,
    pub docs: Option<String>,
    pub params: Vec<ParamDecl>,
    pub returns: ReturnType,
    pub effects: Vec<EffectKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub handle: String,
    /// 相对句柄根的技能文件路径。
    pub path: String,
}

pub fn is_starlark_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !crate::node::is_keyword(name)
}
