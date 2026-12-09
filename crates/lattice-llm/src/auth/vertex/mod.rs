// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Vertex AI 独立 Google Desktop OAuth 登录、按需单飞刷新、登出与移除生命周期。

use std::sync::{Arc, Mutex, OnceLock};

use chrono::{TimeDelta, Utc};
use tokio::sync::{Notify, oneshot, watch};

use super::{
    AuthError, AuthStore, Credentials, Secret, UpdateError, format,
    oauth::{
        self, Clock, LoginControl, LoginError, OAuthAccessToken, Phase, Redaction,
        RevocationStatus, SensitiveLoginUrl, valid_access_token,
    },
};
use crate::LlmError;
use endpoint::{HttpVertexTokenEndpoint, RefreshFailure, VertexTokenEndpoint};

mod endpoint;
mod login;

pub use login::VertexLogin;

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
    LlmError::Credential {
        message: format!("Vertex login: {reason}"),
    }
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
    store: AuthStore,
    endpoint: Arc<dyn VertexTokenEndpoint>,
    clock: Clock,
    state: Mutex<State>,
    operation: tokio::sync::Mutex<()>,
    changed: Notify,
    #[cfg(test)]
    before_login_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    next_flight: u64,
    flight: Option<Arc<Flight>>,
    cleaning: usize,
    active: usize,
    stopped: bool,
    logins_stopped: bool,
    worker_failed: bool,
    blocked_generation: Option<u64>,
    login: Option<Arc<LoginControl>>,
}

struct Flight {
    id: u64,
    generation: u64,
    completion: watch::Receiver<Option<Result<u64, LlmError>>>,
    credentials: OnceLock<Arc<Credentials>>,
}

impl Flight {
    async fn wait(&self) -> Result<u64, LlmError> {
        let mut completion = self.completion.clone();
        loop {
            if let Some(result) = completion.borrow_and_update().clone() {
                return result;
            }
            completion
                .changed()
                .await
                .map_err(|_| credential_error("credential worker failed"))?;
        }
    }
}

impl VertexAuth {
    pub(crate) fn new(store: AuthStore, roots: Vec<reqwest::Certificate>) -> Self {
        let clock: Clock = Arc::new(Utc::now);
        let endpoint = Arc::new(HttpVertexTokenEndpoint::new(roots, clock.clone()));
        Self::with_dependencies(store, endpoint, clock)
    }

    #[cfg(test)]
    pub(crate) fn with_test_refresh(
        store: AuthStore,
        next_access: &'static str,
        clock: Clock,
    ) -> Self {
        struct RefreshOnlyEndpoint {
            next_access: &'static str,
            clock: Clock,
        }
        impl VertexTokenEndpoint for RefreshOnlyEndpoint {
            fn exchange<'a>(
                &'a self,
                _grant: endpoint::CodeGrant<'a>,
            ) -> futures::future::BoxFuture<
                'a,
                Result<endpoint::UnverifiedLogin, endpoint::ExchangeFailure>,
            > {
                Box::pin(async {
                    Err(endpoint::ExchangeFailure::Other(LlmError::Other(
                        "测试桩不处理换码".into(),
                    )))
                })
            }
            fn verify<'a>(
                &'a self,
                _login: endpoint::UnverifiedLogin,
                _client_id: &'a str,
                _nonce: &'a str,
            ) -> futures::future::BoxFuture<'a, Result<(format::Account, format::Tokens), LlmError>>
            {
                Box::pin(async { Err(LlmError::Other("测试桩不处理验签".into())) })
            }
            fn refresh<'a>(
                &'a self,
                _client_id: &'a str,
                _client_secret: &'a str,
                previous: &'a format::Tokens,
            ) -> futures::future::BoxFuture<'a, Result<format::Tokens, RefreshFailure>>
            {
                let next_access = self.next_access;
                let prev_refresh = previous.refresh_token.0.clone();
                let prev_id = previous.id_token.0.clone();
                let prev_scopes = previous.scopes.clone();
                let expiry = ((self.clock)() + TimeDelta::hours(1)).to_rfc3339();
                Box::pin(async move {
                    Ok(format::Tokens {
                        access_token: Secret(next_access.into()),
                        refresh_token: Secret(prev_refresh),
                        id_token: Secret(prev_id),
                        expires_at: expiry,
                        scopes: prev_scopes,
                    })
                })
            }
            fn revoke<'a>(
                &'a self,
                _refresh_token: &'a str,
            ) -> futures::future::BoxFuture<'a, Result<(), LlmError>> {
                Box::pin(async { Ok(()) })
            }
        }
        Self::with_dependencies(
            store,
            Arc::new(RefreshOnlyEndpoint {
                next_access,
                clock: clock.clone(),
            }),
            clock,
        )
    }

    fn with_dependencies(
        store: AuthStore,
        endpoint: Arc<dyn VertexTokenEndpoint>,
        clock: Clock,
    ) -> Self {
        Self(Arc::new(Manager {
            store,
            endpoint,
            clock,
            state: Mutex::default(),
            operation: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
            #[cfg(test)]
            before_login_write: Mutex::new(None),
        }))
    }

    /// 每次模型请求前取得可用 token；剩余有效期不足 300 秒时单飞刷新并原子写回。
    pub(crate) async fn access_token(&self) -> Result<OAuthAccessToken, LlmError> {
        let flight = {
            let mut state = self.0.state.lock().expect("Vertex OAuth 状态锁");
            if state.stopped || state.cleaning != 0 {
                return Err(credential_error(
                    "credential lifecycle is stopping or signing out",
                ));
            }
            if let Some(flight) = &state.flight {
                flight.clone()
            } else {
                let (completion, receiver) = watch::channel(None);
                state.next_flight += 1;
                let flight = Arc::new(Flight {
                    id: state.next_flight,
                    generation: state.generation,
                    completion: receiver,
                    credentials: OnceLock::new(),
                });
                state.flight = Some(flight.clone());
                state.active += 1;
                let worker_flight = flight.clone();
                let manager = self.0.clone();
                tokio::spawn(async move {
                    let mut worker = Worker::new(manager.clone(), Work::Refresh(worker_flight.id));
                    let result = manager.read_or_refresh(worker_flight.generation).await;
                    let result = result.map(|(generation, credentials)| {
                        let _ = worker_flight.credentials.set(credentials);
                        generation
                    });
                    completion.send_replace(Some(result));
                    worker.finished = true;
                });
                flight
            }
        };
        let generation = flight.wait().await?;
        let state = self.0.state.lock().expect("Vertex OAuth 状态锁");
        if state.generation != generation || state.cleaning != 0 || state.stopped {
            return Err(credential_error("credentials changed before use"));
        }
        let credentials = flight
            .credentials
            .get()
            .ok_or_else(|| credential_error("credential worker returned no material"))?
            .clone();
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
        let (sender, receiver) = oneshot::channel();
        let (flight, login) = {
            let mut state = self.0.state.lock().expect("Vertex OAuth 状态锁");
            if state.stopped {
                return Err(AuthError::Internal("Vertex OAuth is stopping"));
            }
            state.cleaning += 1;
            state.active += 1;
            (state.flight.clone(), state.login.clone())
        };
        if let Some(login) = login {
            login.cancel();
        }
        let manager = self.0.clone();
        tokio::spawn(async move {
            let mut worker = Worker::new(manager.clone(), Work::Cleanup);
            // 先接收可能已轮换的最新 refresh token，再发起远端撤销与本地清理。
            if let Some(flight) = flight {
                let _ = flight.wait().await;
            }
            let result = manager.clean(remove).await;
            let _ = sender.send(result);
            worker.finished = true;
        });
        receiver
            .await
            .map_err(|_| AuthError::Internal("Vertex cleanup worker failed"))?
    }

    /// 停止登录准入并取消活动登录，已接管 Turn 仍可取得 token。
    pub fn stop_logins(&self) {
        let login = {
            let mut state = self.0.state.lock().expect("Vertex OAuth 状态锁");
            state.logins_stopped = true;
            state.login.clone()
        };
        if let Some(login) = login {
            login.cancel();
        }
    }

    /// 关闭新操作并排空已接纳的网络操作及必要文件写入。
    pub async fn shutdown(&self) -> Result<(), AuthError> {
        self.stop_logins();
        self.0.state.lock().expect("Vertex OAuth 状态锁").stopped = true;
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.0.state.lock().expect("Vertex OAuth 状态锁");
                if state.active == 0 {
                    return if state.worker_failed {
                        Err(AuthError::Internal("Vertex OAuth worker failed"))
                    } else {
                        Ok(())
                    };
                }
            }
            changed.await;
        }
    }
}

impl Manager {
    async fn load(&self) -> Result<Credentials, AuthError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.load())
            .await
            .map_err(|_| AuthError::Internal("credential read worker failed"))?
    }

    async fn update(
        &self,
        expected: Arc<Credentials>,
        update: impl FnOnce(&mut format::Credential) -> bool + Send + 'static,
    ) -> Result<Arc<Credentials>, UpdateError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.update_vertex(&expected, update).map(Arc::new))
            .await
            .map_err(|_| {
                UpdateError::Storage(AuthError::Internal("credential update worker failed"))
            })?
    }

    async fn delete(&self, expected: Arc<Credentials>) -> Result<bool, UpdateError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store.delete_vertex(&expected).map(|(removed, _)| removed)
        })
        .await
        .map_err(|_| UpdateError::Storage(AuthError::Internal("credential delete worker failed")))?
    }

    async fn read_or_refresh(&self, generation: u64) -> Result<(u64, Arc<Credentials>), LlmError> {
        let _operation = self.operation.lock().await;
        {
            let state = self.state.lock().expect("Vertex OAuth 状态锁");
            if state.generation != generation || state.blocked_generation == Some(generation) {
                return Err(credential_error(
                    "credential generation is no longer usable; sign in again",
                ));
            }
        }
        let credentials = Arc::new(self.load().await.map_err(storage_error)?);
        let (client_id, client_secret, tokens) = material(&credentials)?;
        let expiry = chrono::DateTime::parse_from_rfc3339(&tokens.expires_at)
            .map_err(|_| storage_error(AuthError::InvalidFile("invalid expiry")))?;
        if expiry.signed_duration_since((self.clock)()) >= TimeDelta::seconds(300) {
            return Ok((generation, credentials));
        }
        let result = match self
            .endpoint
            .refresh(client_id, client_secret, tokens)
            .await
        {
            Ok(reply) => {
                self.update(credentials.clone(), move |entry| {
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
                if let Err(error) = self.update(credentials.clone(), clear_session).await {
                    return Err(self.failed_update(generation, &credentials, error).await);
                }
                self.advance_generation();
                return Err(credential_error(&format!(
                    "token refresh failed ({code}); run lattice auth login vertex"
                )));
            }
            Err(RefreshFailure::Other(error)) => {
                return Err(Redaction::new(&credentials).apply(error));
            }
        };
        match result {
            Ok(credentials) => Ok((self.advance_generation(), credentials)),
            Err(error) => Err(self.failed_update(generation, &credentials, error).await),
        }
    }

    async fn failed_update(
        &self,
        generation: u64,
        expected: &Credentials,
        error: UpdateError,
    ) -> LlmError {
        let error = match error {
            UpdateError::Conflict => {
                return credential_error("credentials changed during refresh; retry the request");
            }
            UpdateError::Storage(error) => error,
        };
        // rename 后的错误不代表旧记录仍在；重读只核对可见状态，不宣称持久化成功。
        self.state
            .lock()
            .expect("Vertex OAuth 状态锁")
            .blocked_generation = Some(generation);
        let observation = match self.load().await {
            Ok(current)
                if current.0.providers.get("vertex") == expected.0.providers.get("vertex") =>
            {
                "previous credential record is still visible"
            }
            Ok(_) => "credential record changed; durability was not confirmed",
            Err(_) => "credential record could not be reread",
        };
        LlmError::Config {
            message: crate::transport::bound_diagnostic(&format!(
                "Vertex credential storage failed: {error}; {observation}; sign in again"
            )),
        }
    }

    fn advance_generation(&self) -> u64 {
        let mut state = self.state.lock().expect("Vertex OAuth 状态锁");
        state.generation += 1;
        state.blocked_generation = None;
        state.generation
    }

    async fn clean(&self, remove: bool) -> Result<RemoveVertexResult, AuthError> {
        let _operation = self.operation.lock().await;
        let generation = self.advance_generation();
        self.state
            .lock()
            .expect("Vertex OAuth 状态锁")
            .blocked_generation = Some(generation);
        let credentials = Arc::new(self.load().await?);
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
            self.delete(credentials)
                .await
                .map_err(|error| self.cleanup_update_error(error))?
        } else {
            let had_session = matches!(
                credentials.0.providers.get("vertex"),
                Some(format::Credential::Vertex {
                    account: Some(_),
                    tokens: Some(_),
                    ..
                })
            );
            self.update(credentials, clear_session)
                .await
                .map_err(|error| self.cleanup_update_error(error))?;
            had_session
        };
        self.state
            .lock()
            .expect("Vertex OAuth 状态锁")
            .blocked_generation = None;
        Ok(RemoveVertexResult {
            removed,
            revocation,
        })
    }

    fn cleanup_update_error(&self, error: UpdateError) -> AuthError {
        match error {
            UpdateError::Conflict => {
                self.state
                    .lock()
                    .expect("Vertex OAuth 状态锁")
                    .blocked_generation = None;
                AuthError::Internal("Vertex credentials changed during operation")
            }
            UpdateError::Storage(error) => error,
        }
    }
}

struct Worker {
    manager: Arc<Manager>,
    work: Work,
    finished: bool,
}

enum Work {
    Refresh(u64),
    Cleanup,
    Login(Arc<LoginControl>),
}

impl Worker {
    fn new(manager: Arc<Manager>, work: Work) -> Self {
        Self {
            manager,
            work,
            finished: false,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = self.manager.state.lock().expect("Vertex OAuth 状态锁");
        match &self.work {
            Work::Refresh(id) => {
                if state.flight.as_ref().is_some_and(|flight| flight.id == *id) {
                    state.flight = None;
                }
            }
            Work::Cleanup => state.cleaning -= 1,
            Work::Login(login) => {
                if state
                    .login
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, login))
                {
                    state.login = None;
                }
            }
        }
        state.active -= 1;
        if !self.finished {
            state.worker_failed = true;
            state.blocked_generation = Some(state.generation);
        }
        self.manager.changed.notify_waiters();
    }
}

fn material(credentials: &Credentials) -> Result<(&str, &str, &format::Tokens), LlmError> {
    match credentials.0.providers.get("vertex") {
        Some(format::Credential::Vertex {
            client_id,
            client_secret,
            tokens: Some(tokens),
            ..
        }) if !client_id.0.is_empty()
            && !client_secret.0.is_empty()
            && has_cloud_scope(&tokens.scopes)
            && valid_access_token(&tokens.access_token.0) =>
        {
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

fn storage_error(error: AuthError) -> LlmError {
    LlmError::Config {
        message: format!("Vertex credential storage failed: {error}"),
    }
}

#[cfg(test)]
mod tests;
