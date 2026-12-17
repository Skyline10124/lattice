// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use crate::{CxpGateway, GatewayError};
use lattice_cxp::{NodeName, parse_node_names};
use lattice_store::{
    ProtectedKind, ProtectionError, byte_offset_line, check_protected, read_regular_file,
};
use serde::Deserialize;
use std::io::ErrorKind;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nodes {
    default: Option<toml::Spanned<Vec<String>>>,
}

impl CxpGateway {
    pub fn default_node_names(&self) -> Result<Vec<NodeName>, GatewayError> {
        let path = self.home()?.join(".lattice/nodes.toml");
        let file = path.display();
        match check_protected(&path, ProtectedKind::RegularFile, self.expected_uid) {
            Ok(()) => (),
            Err(ProtectionError::Inspect(e)) if e.kind() == ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(GatewayError(format!("{file}：{e}"))),
        }
        let content =
            read_regular_file(&path, 65_536).map_err(|e| GatewayError(format!("{file}：{e}")))?;
        let nodes: Nodes = toml::from_str(&content).map_err(|e: toml::de::Error| {
            let line = byte_offset_line(&content, e.span().map_or(0, |s| s.start));
            GatewayError(format!(
                "{file} 第 {line} 行（允许的键 default）：{}",
                e.message()
            ))
        })?;
        let Some(names) = nodes.default else {
            return Ok(Vec::new());
        };
        parse_node_names(names.get_ref()).map_err(|e| {
            let line = byte_offset_line(&content, names.span().start);
            GatewayError(format!("{file} 第 {line} 行（键 default）：{e}"))
        })
    }
}
