// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use chrono::{TimeDelta, Utc};

use super::{
    AuthError, AuthStore, Credentials, Secret, format,
    lifecycle::{Lifecycle, OAuthLogin, RefreshResult},
    oauth::{
        self, Clock, LoginControl, LoginError, OAuthAccessToken, Redaction, RevocationStatus,
        SensitiveLoginUrl, valid_access_token,
    },
};
use endpoint::{HttpTokenEndpoint, RefreshFailure, TokenEndpoint};

mod endpoint;
use crate::LlmError;

const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";

fn host_id() -> Result<Secret, LlmError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| failure("system randomness unavailable"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Secret(uuid::Uuid::from_bytes(bytes).urn().to_string()))
}

fn failure(reason: &str) -> LlmError {
    super::lifecycle::login_failure("ChatGPT", reason)
}

/// 网关共享的 SIWC 生命周期句柄；所有秘密与刷新细节留在本库内。
#[derive(Clone)]
pub struct ChatgptAuth(Arc<Manager>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoveChatgptResult {
    pub removed: bool,
    pub revocation: RevocationStatus,
}

struct Manager {
    life: Arc<Lifecycle>,
    endpoint: Arc<dyn TokenEndpoint>,
    clock: Clock,
}

impl ChatgptAuth {
    pub(crate) fn new(store: AuthStore, roots: Vec<reqwest::Certificate>) -> Self {
        let clock: Clock = Arc::new(Utc::now);
        let endpoint = Arc::new(HttpTokenEndpoint::new(roots, clock.clone()));
        Self::with_dependencies(store, endpoint, clock)
    }

    fn with_dependencies(store: AuthStore, endpoint: Arc<dyn TokenEndpoint>, clock: Clock) -> Self {
        Self(Arc::new(Manager {
            life: Lifecycle::new("chatgpt", "ChatGPT", store),
            endpoint,
            clock,
        }))
    }

    /// 每次使用前取得可用 token；等待者取消不撤销已经接纳的轮换与写回。
    pub(crate) async fn access_token(&self) -> Result<OAuthAccessToken, LlmError> {
        let manager = self.0.clone();
        let (generation, credentials) = self
            .0
            .life
            .access(move |generation| {
                Box::pin(async move { manager.read_or_refresh(generation).await })
            })
            .await?;
        let (_, tokens) = material(&credentials)?;
        let token = tokens.access_token.0.clone();
        Ok(OAuthAccessToken::new(
            "ChatGPT",
            &token,
            credentials,
            generation,
        ))
    }

    /// 目录替换与清理的开始共用状态锁，remove 返回后旧响应不能恢复缓存。
    pub(crate) fn with_current_token<T>(
        &self,
        token: &OAuthAccessToken,
        publish: impl FnOnce() -> T,
    ) -> Result<T, LlmError> {
        self.0.life.with_current(
            token.generation,
            "credentials changed before model directory publication",
            publish,
        )
    }

    /// 只尝试一次远端撤销；成功清除本地 token 后保留注册、账号和 host。
    pub async fn logout(&self) -> Result<RevocationStatus, AuthError> {
        Ok(self.clean(false).await?.revocation)
    }

    /// 移除注册与账号并删除账号模型缓存，保留已经存在的 host。
    pub async fn remove(&self) -> Result<RemoveChatgptResult, AuthError> {
        self.clean(true).await
    }

    async fn clean(&self, remove: bool) -> Result<RemoveChatgptResult, AuthError> {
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
        let (client_id, tokens) = material(&credentials)?;
        let expiry = chrono::DateTime::parse_from_rfc3339(&tokens.expires_at)
            .map_err(|_| life.storage_error(AuthError::InvalidFile("invalid expiry")))?;
        if expiry.signed_duration_since((self.clock)()) >= TimeDelta::seconds(300) {
            return Ok((generation, credentials));
        }
        let result = match self.endpoint.refresh(client_id, tokens).await {
            Ok(reply) => {
                life.update(credentials.clone(), move |entry| {
                    let format::Credential::Chatgpt {
                        tokens: Some(tokens),
                        ..
                    } = entry
                    else {
                        unreachable!("compared token record remains present")
                    };
                    *tokens = reply;
                    true
                })
                .await
            }
            Err(RefreshFailure::InvalidToken(code)) => {
                if let Err(error) = life.update(credentials.clone(), clear_tokens).await {
                    return Err(life.failed_update(generation, &credentials, error).await);
                }
                life.advance_generation();
                return Err(credential_error(&format!(
                    "token refresh failed ({code}); run lattice auth login chatgpt"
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

    async fn clean(&self, remove: bool) -> Result<RemoveChatgptResult, AuthError> {
        let life = &self.life;
        let _operation = life.operation.lock().await;
        let generation = life.advance_generation();
        life.block(generation);
        let credentials = Arc::new(life.load().await?);
        let removed = matches!(credentials.0.providers.get("chatgpt"), Some(format::Credential::Chatgpt {
            client_id, account, tokens, ..
        }) if client_id.is_some() || account.is_some() || tokens.is_some());
        let revocation = match credentials.0.providers.get("chatgpt") {
            Some(format::Credential::Chatgpt {
                client_id: Some(client),
                tokens: Some(tokens),
                ..
            }) => {
                match self
                    .endpoint
                    .revoke(&client.0, &tokens.refresh_token.0)
                    .await
                {
                    Ok(()) => RevocationStatus::Confirmed,
                    Err(_) => RevocationStatus::Unconfirmed,
                }
            }
            _ => RevocationStatus::NotNeeded,
        };
        let credentials = life
            .update(credentials, clear_tokens)
            .await
            .map_err(|error| life.cleanup_update_error(error))?;
        if remove {
            let cache = life.store.directory.join("cache/chatgpt-models.json");
            tokio::task::spawn_blocking(move || match std::fs::remove_file(cache) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(AuthError::io("remove ChatGPT model cache", error)),
            })
            .await
            .map_err(|_| AuthError::Internal("model cache removal worker failed"))??;
            life.update(credentials, |entry| {
                let format::Credential::Chatgpt {
                    client_id, account, ..
                } = entry
                else {
                    unreachable!("ChatGPT entry has the expected type")
                };
                let changed = client_id.is_some() || account.is_some();
                *client_id = None;
                *account = None;
                changed
            })
            .await
            .map_err(|error| life.cleanup_update_error(error))?;
        }
        life.unblock();
        Ok(RemoveChatgptResult {
            removed,
            revocation,
        })
    }
}

fn material(credentials: &Credentials) -> Result<(&str, &format::Tokens), LlmError> {
    match credentials.0.providers.get("chatgpt") {
        Some(format::Credential::Chatgpt {
            client_id: Some(client),
            tokens: Some(tokens),
            ..
        }) if client.0 != "dynamic_agent_client"
            && tokens.scopes.iter().any(|scope| scope == DIRECT_SCOPE)
            && valid_access_token(&tokens.access_token.0) =>
        {
            Ok((&client.0, tokens))
        }
        _ => Err(credential_error(
            "not signed in or missing direct permission; run lattice auth login chatgpt",
        )),
    }
}

fn clear_tokens(entry: &mut format::Credential) -> bool {
    let format::Credential::Chatgpt { tokens, .. } = entry else {
        unreachable!("ChatGPT entry has the expected type")
    };
    tokens.take().is_some()
}

fn credential_error(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("ChatGPT: {reason}"),
    }
}

#[cfg(test)]
mod tests;

mod login;
