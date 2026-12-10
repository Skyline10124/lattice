// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Vertex AI 独立 Google Desktop OAuth 登录、按需单飞刷新、登出与移除生命周期。

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use tokio::sync::{mpsc, oneshot};

use super::{
    AuthError, AuthStore, Credentials, Secret, format,
    lifecycle::{Lifecycle, OAuthLogin, RefreshResult},
    oauth::{
        self, Clock, LoginControl, LoginError, OAuthAccessToken, Redaction, RevocationStatus,
        SensitiveLoginUrl, valid_access_token,
    },
};
use crate::LlmError;
use endpoint::{HttpVertexTokenEndpoint, RefreshFailure, VertexTokenEndpoint};

mod endpoint;
mod login;

pub(super) const CLOUD_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform.read-only",
    "https://www.googleapis.com/auth/cloud-platform",
];

pub(super) fn has_cloud_scope(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|scope| CLOUD_SCOPES.contains(&scope.as_str()))
}

fn failure(reason: &str) -> LlmError {
    super::lifecycle::login_failure("Vertex", reason)
}

/// 网关共享的 Vertex OAuth 生命周期句柄；所有秘密与刷新细节留在本库内。
#[derive(Clone)]
pub struct VertexAuth(Arc<Manager>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoveVertexResult {
    pub removed: bool,
    pub revocation: RevocationStatus,
}

struct Manager {
    life: Arc<Lifecycle>,
    endpoint: Arc<dyn VertexTokenEndpoint>,
    clock: Clock,
}

impl VertexAuth {
    pub(crate) fn new(store: AuthStore, roots: Vec<reqwest::Certificate>) -> Self {
        let clock: Clock = Arc::new(Utc::now);
        let endpoint = Arc::new(HttpVertexTokenEndpoint::new(roots, clock.clone()));
        Self::with_dependencies(store, endpoint, clock)
    }

    fn with_dependencies(
        store: AuthStore,
        endpoint: Arc<dyn VertexTokenEndpoint>,
        clock: Clock,
    ) -> Self {
        Self(Arc::new(Manager {
            life: Lifecycle::new("vertex", "Vertex", store),
            endpoint,
            clock,
        }))
    }

    /// 每次模型请求前取得可用 token；剩余有效期不足 300 秒时单飞刷新并原子写回。
    pub(crate) async fn access_token(&self) -> Result<OAuthAccessToken, LlmError> {
        let manager = self.0.clone();
        let (generation, credentials) = self
            .0
            .life
            .access(move |generation| {
                Box::pin(async move { manager.read_or_refresh(generation).await })
            })
            .await?;
        let (_, _, tokens) = material(&credentials)?;
        let token = tokens.access_token.0.clone();
        Ok(OAuthAccessToken::new(
            "Vertex",
            &token,
            credentials,
            generation,
        ))
    }

    /// 尝试单次远端撤销后清除本地 `account` 与 `tokens`，保留 `client_id` 与 `client_secret`。
    pub async fn logout(&self) -> Result<RevocationStatus, AuthError> {
        Ok(self.clean(false).await?.revocation)
    }

    /// 存在 token 时先尝试单次远端撤销，随后从 `auth.json` 中整条删除 `"vertex"` 记录。
    pub async fn remove(&self) -> Result<RemoveVertexResult, AuthError> {
        self.clean(true).await
    }

    async fn clean(&self, remove: bool) -> Result<RemoveVertexResult, AuthError> {
        let manager = self.0.clone();
        self.0
            .life
            .clean(move || Box::pin(async move { manager.clean(remove).await }))
            .await
    }

    /// 停止登录准入并取消活动登录，已接管 Turn 仍可取得 token。
    pub fn stop_logins(&self) {
        self.0.life.stop_logins();
    }

    /// 关闭新操作并排空已接纳的网络操作及必要文件写入。
    pub async fn shutdown(&self) -> Result<(), AuthError> {
        self.0.life.shutdown().await
    }
}

impl Manager {
    async fn read_or_refresh(&self, generation: u64) -> RefreshResult {
        let life = &self.life;
        let _operation = life.operation.lock().await;
        life.ensure_usable(generation)?;
        let credentials = Arc::new(
            life.load()
                .await
                .map_err(|error| life.storage_error(error))?,
        );
        let (client_id, client_secret, tokens) = material(&credentials)?;
        let expiry = chrono::DateTime::parse_from_rfc3339(&tokens.expires_at)
            .map_err(|_| life.storage_error(AuthError::InvalidFile("invalid expiry")))?;
        if expiry.signed_duration_since((self.clock)()) >= TimeDelta::seconds(300) {
            return Ok((generation, credentials));
        }
        let result = match self
            .endpoint
            .refresh(client_id, client_secret, tokens)
            .await
        {
            Ok(reply) => {
                life.update(credentials.clone(), move |entry| {
                    let format::Credential::Vertex {
                        tokens: Some(tokens),
                        ..
                    } = entry
                    else {
                        unreachable!("已核对的 Vertex token 记录必然存在")
                    };
                    *tokens = reply;
                    true
                })
                .await
            }
            Err(RefreshFailure::InvalidToken(code)) => {
                // `format.rs` 约束 Vertex 的 `account` 与 `tokens` 同存同省，失效时必须一并清空。
                if let Err(error) = life.update(credentials.clone(), clear_session).await {
                    return Err(life.failed_update(generation, &credentials, error).await);
                }
                life.advance_generation();
                return Err(credential_error(&format!(
                    "token refresh failed ({code}); run lattice auth login vertex"
                )));
            }
            Err(RefreshFailure::Other(error)) => {
                return Err(Redaction::new(&credentials).apply(error));
            }
        };
        match result {
            Ok(credentials) => Ok((life.advance_generation(), credentials)),
            Err(error) => Err(life.failed_update(generation, &credentials, error).await),
        }
    }

    async fn clean(&self, remove: bool) -> Result<RemoveVertexResult, AuthError> {
        let life = &self.life;
        let _operation = life.operation.lock().await;
        let generation = life.advance_generation();
        life.block(generation);
        let credentials = Arc::new(life.load().await?);
        let revocation = match credentials.0.providers.get("vertex") {
            Some(format::Credential::Vertex {
                tokens: Some(tokens),
                ..
            }) => match self.endpoint.revoke(&tokens.refresh_token.0).await {
                Ok(()) => RevocationStatus::Confirmed,
                Err(_) => RevocationStatus::Unconfirmed,
            },
            _ => RevocationStatus::NotNeeded,
        };
        let removed = if remove {
            life.delete(credentials)
                .await
                .map_err(|error| life.cleanup_update_error(error))?
        } else {
            let had_session = matches!(
                credentials.0.providers.get("vertex"),
                Some(format::Credential::Vertex {
                    account: Some(_),
                    tokens: Some(_),
                    ..
                })
            );
            life.update(credentials, clear_session)
                .await
                .map_err(|error| life.cleanup_update_error(error))?;
            had_session
        };
        life.unblock();
        Ok(RemoveVertexResult {
            removed,
            revocation,
        })
    }
}

fn material(credentials: &Credentials) -> Result<(&str, &str, &format::Tokens), LlmError> {
    match credentials.0.providers.get("vertex") {
        Some(format::Credential::Vertex {
            client_id,
            client_secret,
            tokens: Some(tokens),
            ..
        }) if has_cloud_scope(&tokens.scopes) && valid_access_token(&tokens.access_token.0) => {
            Ok((&client_id.0, &client_secret.0, tokens))
        }
        Some(format::Credential::Vertex { .. }) => Err(credential_error(
            "not signed in or missing cloud permission; run lattice auth login vertex",
        )),
        _ => Err(credential_error(
            "OAuth client is not configured; run lattice auth set vertex",
        )),
    }
}

fn clear_session(entry: &mut format::Credential) -> bool {
    let format::Credential::Vertex {
        account, tokens, ..
    } = entry
    else {
        unreachable!("Vertex 凭据条目类型必然匹配")
    };
    let cleared_account = account.take().is_some();
    let cleared_tokens = tokens.take().is_some();
    cleared_account || cleared_tokens
}

fn credential_error(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("Vertex: {reason}"),
    }
}

#[cfg(test)]
mod tests;
