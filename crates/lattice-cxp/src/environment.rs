// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 环境简述、句柄、效果与使用模式的形状校验。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::frame::json_len_within;
use crate::{ValidationError, is_starlark_identifier};

/// 环境简述紧凑 JSON 序列化的最大字节数（4 KiB）。
const MAX_ENVIRONMENT_SUMMARY_BYTES: usize = 4096;

/// 效果种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EffectKind {
    /// 可寻址状态变更。
    Write,
    /// 子进程或设备动作执行。
    Exec,
    /// 网络外发或物理信号输出。
    Emit,
}

/// 句柄使用模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Mode {
    Read,
    ReadWrite,
}

/// `seam` 边的方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SeamDirection {
    Integrity,
    Confidentiality,
}

/// `seam` 闸口的放行策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SeamPolicy {
    Allow,
    Deny,
}

/// 节点授予的具名资源实例描述。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handle {
    pub name: String,
    pub kind: String,
    pub effects: Vec<EffectKind>,
    pub modes: Vec<Mode>,
    pub attributes: BTreeMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// 连接一个句柄的效果与另一个句柄的使用方式的静态边。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seam {
    pub from: String,
    pub to: String,
    pub direction: SeamDirection,
    pub policy: SeamPolicy,
}

/// `describe` 返回的已校验环境简述。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnvironmentSummary {
    handles: Vec<Handle>,
    seams: Vec<Seam>,
}

pub(super) fn valid_path(path: &Path) -> bool {
    // Path::components 会略过路径中间的点分量，须按原始分隔符检查。
    path.is_absolute()
        && !path
            .as_os_str()
            .as_encoded_bytes()
            .split(|&b| b == b'/')
            .any(|part| part == b"." || part == b"..")
}

impl EnvironmentSummary {
    /// 构造并校验环境简述的唯一入口（同时供 `Deserialize` 复用）。
    pub fn new(handles: Vec<Handle>, seams: Vec<Seam>) -> Result<Self, ValidationError> {
        let mut names = BTreeSet::new();
        for handle in &handles {
            if handle.name.is_empty() {
                return Err(ValidationError("环境简述中的句柄名称不能为空".into()));
            }
            for name in [&handle.name, &handle.kind] {
                if !is_starlark_identifier(name) {
                    return Err(ValidationError(format!(
                        "句柄名或种类不是合法标识符：{name}"
                    )));
                }
            }
            if let Some(path) = &handle.path
                && !valid_path(path)
            {
                return Err(ValidationError(format!(
                    "目录句柄路径不合法：{}",
                    path.display()
                )));
            }
            if !names.insert(handle.name.as_str()) {
                return Err(ValidationError(format!(
                    "环境简述中的句柄名称重复：{}",
                    handle.name
                )));
            }
        }

        for seam in &seams {
            if !names.contains(seam.from.as_str()) {
                return Err(ValidationError(format!(
                    "环境简述中的边引用了未知的起点句柄：{}",
                    seam.from
                )));
            }
            if !names.contains(seam.to.as_str()) {
                return Err(ValidationError(format!(
                    "环境简述中的边引用了未知的终点句柄：{}",
                    seam.to
                )));
            }
        }

        let summary = Self { handles, seams };
        let within = json_len_within(&summary, MAX_ENVIRONMENT_SUMMARY_BYTES)
            .map_err(|err| ValidationError(format!("环境简述序列化失败：{err}")))?;
        if within.is_none() {
            return Err(ValidationError(format!(
                "环境简述紧凑 JSON 序列化超过上限 {MAX_ENVIRONMENT_SUMMARY_BYTES} 字节"
            )));
        }

        Ok(summary)
    }

    /// 返回已校验的句柄列表。
    pub fn handles(&self) -> &[Handle] {
        &self.handles
    }

    /// 返回已校验的 `seam` 边集。
    pub fn seams(&self) -> &[Seam] {
        &self.seams
    }
}

#[derive(Deserialize)]
struct RawEnvironmentSummary {
    handles: Vec<Handle>,
    seams: Vec<Seam>,
}

impl<'de> Deserialize<'de> for EnvironmentSummary {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawEnvironmentSummary::deserialize(deserializer)?;
        Self::new(raw.handles, raw.seams).map_err(serde::de::Error::custom)
    }
}
