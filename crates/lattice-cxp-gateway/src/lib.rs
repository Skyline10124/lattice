// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! CXP 节点的配置、开轮连接与子调用结算。

mod call;
mod config;
mod connection;
mod settle;

use connection::{Connection, Endpoint, step};
use lattice_cxp::{DescribeOk, NodeName, node_socket_path};
use lattice_store::StateLayout;
pub use settle::SubcallSettlement;
use std::{
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};

#[derive(Debug)]
pub struct GatewayError(String);

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GatewayError {}

pub struct CxpGateway {
    home: Option<PathBuf>,
    layout: StateLayout,
    expected_uid: u32,
}

impl CxpGateway {
    pub fn new(home: Option<PathBuf>, layout: StateLayout, expected_uid: u32) -> Self {
        Self {
            home,
            layout,
            expected_uid,
        }
    }

    fn home(&self) -> Result<&Path, GatewayError> {
        match self.home.as_deref() {
            None => Err(GatewayError("未设置 HOME，无法定位 CXP 配置目录".into())),
            Some(home) if !home.is_absolute() => Err(GatewayError(format!(
                "HOME 必须是绝对路径，收到 {}",
                home.display()
            ))),
            Some(home) => Ok(home),
        }
    }

    /// 按给定顺序连接，所有节点共用准备期限。整组通过核对才交给调用方。
    pub async fn open(
        &self,
        node_names: &[NodeName],
        deadline: Instant,
    ) -> Result<Vec<CxpMount>, GatewayError> {
        if node_names.is_empty() {
            return Ok(Vec::new());
        }
        let home = self.home()?;
        let mut roots = [
            ("LATTICE 配置目录", home.join(".lattice")),
            ("LATTICE 状态目录", self.layout.lattice_root().to_owned()),
        ];
        for (_, root) in &mut roots {
            let path = root.display();
            let expired =
                || GatewayError(format!("解析 LATTICE 目录 {path} 的真实路径时到达准备期限"));
            if Instant::now() >= deadline {
                return Err(expired());
            }
            *root = timeout_at(deadline, tokio::fs::canonicalize(&root))
                .await
                .map_err(|_| expired())?
                .map_err(|e| {
                    GatewayError(format!("无法解析 LATTICE 目录 {path} 的真实路径：{e}"))
                })?;
        }
        let mut mounts = Vec::with_capacity(node_names.len());
        for name in node_names {
            let endpoint = Endpoint {
                name: name.clone(),
                path: node_socket_path(home, name),
                uid: self.expected_uid,
            };
            let (mut conn, node_id, settle_grace) = endpoint.connect(deadline).await?;
            let description = step(name, deadline, "describe", conn.describe()).await?;
            mounts.push(CxpMount {
                endpoint,
                node_id,
                settle_grace,
                description,
                connection: Mutex::new(Some(conn)),
            });
        }
        for mount in &mounts {
            if Instant::now() >= deadline {
                return Err(GatewayError(format!(
                    "核对 CXP 节点 `{}` 的路径重叠时到达准备期限",
                    mount.name().as_str()
                )));
            }
            mount.check_paths(&roots, &mounts)?;
        }
        Ok(mounts)
    }
}

fn check_overlap(
    mount: &CxpMount,
    path: &Path,
    owner: impl fmt::Display,
    target: &Path,
) -> Result<(), GatewayError> {
    if path.starts_with(target) || target.starts_with(path) {
        return Err(GatewayError(format!(
            "CXP 节点 `{}` 的路径 {} 与 {owner} {} 重叠",
            mount.name().as_str(),
            path.display(),
            target.display()
        )));
    }
    Ok(())
}

pub struct CxpMount {
    endpoint: Endpoint,
    node_id: String,
    settle_grace: Duration,
    description: DescribeOk,
    connection: Mutex<Option<Connection>>,
}

impl CxpMount {
    pub fn name(&self) -> &NodeName {
        &self.endpoint.name
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn description(&self) -> &DescribeOk {
        &self.description
    }

    fn check_paths(
        &self,
        roots: &[(&str, PathBuf)],
        mounts: &[CxpMount],
    ) -> Result<(), GatewayError> {
        for path in self.paths() {
            for (label, root) in roots {
                check_overlap(self, path, label, root)?;
            }
            for other in mounts {
                if self.name() == other.name() {
                    continue;
                }
                let private = other
                    .description
                    .catalog()
                    .private_paths()
                    .iter()
                    .map(PathBuf::as_path);
                for target in other.paths().chain(private) {
                    check_overlap(
                        self,
                        path,
                        format_args!("CXP 节点 `{}` 的路径", other.name().as_str()),
                        target,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        self.description
            .catalog()
            .environment_summary()
            .handles()
            .iter()
            .filter_map(|h| h.path.as_deref())
    }
}

#[cfg(test)]
mod tests;
