// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 维护内置 provider、用户配置的严格解析与合并。

use std::collections::BTreeMap;

use lattice_conversation::{Effort, InputModality, ModelId, ProviderId};
use serde::Deserialize;

use crate::protocol::{Features, Protocol};

mod builtins;
pub(crate) mod config;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Auth {
    Bearer,
    XApiKey,
    XGoogApiKey,
    #[serde(rename = "oauth:chatgpt")]
    OauthChatgpt,
    #[serde(rename = "oauth:vertex")]
    OauthVertex,
    None,
}

impl Auth {
    pub(crate) fn default_for(protocol: Protocol) -> Self {
        match protocol {
            Protocol::ChatCompletions | Protocol::Responses => Self::Bearer,
            Protocol::Messages => Self::XApiKey,
            Protocol::GenerateContent | Protocol::Interactions => Self::XGoogApiKey,
        }
    }
}

/// 手写价格以美元/百万 token 计；缺失字段保留，供元数据层按字段合并。
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModelCost {
    pub(crate) input: Option<f64>,
    pub(crate) output: Option<f64>,
    pub(crate) cache_read: Option<f64>,
    pub(crate) cache_write: Option<f64>,
}

/// 这里只保存手写元数据，缺失值由元数据层补齐。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModelMetadata {
    pub(crate) context: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) input: Option<Vec<InputModality>>,
    pub(crate) reasoning: Option<bool>,
    pub(crate) effort: Option<Vec<Effort>>,
    /// 未指定时继承元数据；所有来源都未指定时，默认支持工具。
    pub(crate) tools: Option<bool>,
    pub(crate) cost: Option<ModelCost>,
    /// 模型级覆盖与 provider 配置合并后的有效 features。
    pub(crate) features: Features,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Provider {
    pub(crate) id: ProviderId,
    pub(crate) protocol: Protocol,
    pub(crate) base_url: String,
    pub(crate) quota_project: Option<String>,
    pub(crate) auth: Auth,
    pub(crate) declared: bool,
    pub(crate) catalog: Option<String>,
    pub(crate) features: Features,
    pub(crate) models: BTreeMap<ModelId, ModelMetadata>,
}

pub(crate) const DEFAULT_VERTEX_LOCATION: &str = "global";

fn is_standard_gcp_project_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    let Some(&last) = bytes.last() else {
        return false;
    };
    first.is_ascii_lowercase()
        && (last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

pub(crate) fn validate_gcp_project_id(value: &str) -> Result<(), &'static str> {
    if value.is_empty() || value.len() > 128 || !value.is_ascii() || value.contains("..") {
        return Err("invalid Google Cloud project ID");
    }
    let valid = match value.split_once(':') {
        Some((domain, id)) => {
            let domain_bytes = domain.as_bytes();
            let domain_ok = domain_bytes
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && domain_bytes
                    .last()
                    .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && domain_bytes.iter().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'-')
                });
            domain_ok && is_standard_gcp_project_id(id)
        }
        None => is_standard_gcp_project_id(value),
    };
    if valid {
        Ok(())
    } else {
        Err("invalid Google Cloud project ID")
    }
}

pub(crate) fn validate_vertex_location(value: &str) -> Result<(), &'static str> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err("invalid Vertex AI location");
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    let valid = (first.is_ascii_lowercase() || first.is_ascii_digit())
        && (last.is_ascii_lowercase() || last.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    if valid {
        Ok(())
    } else {
        Err("invalid Vertex AI location")
    }
}

pub(crate) fn vertex_base_url(project: &str, location: &str) -> String {
    if location == DEFAULT_VERTEX_LOCATION {
        format!(
            "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/publishers/google"
        )
    } else {
        format!(
            "https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}/publishers/google"
        )
    }
}

#[cfg(test)]
mod tests;
