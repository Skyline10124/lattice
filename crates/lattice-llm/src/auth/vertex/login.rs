// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Google Desktop OAuth PKCE 登录状态机：临时 loopback 端口监听、回调核验、换码、验签与提交点守卫。

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
};

use tokio::sync::mpsc;

use super::endpoint::{CodeGrant, ExchangeFailure};
use super::oauth::{CancelOnDrop, Listener, MAX_URL_BYTES, challenge};
use super::*;
use crate::auth::ProviderAuthStatus;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const REQUESTED_SCOPE: &str =
    "openid email https://www.googleapis.com/auth/cloud-platform.read-only";

/// 句柄释放即取消未提交的登录；任务由同一个 VertexAuth 监督并排空。
pub struct VertexLogin {
    authorization: SensitiveLoginUrl,
    input: mpsc::Sender<SensitiveLoginUrl>,
    completion: watch::Receiver<Option<Result<ProviderAuthStatus, LoginError>>>,
    control: Arc<LoginControl>,
}

impl VertexLogin {
    pub fn authorization_url(&self) -> &SensitiveLoginUrl {
        &self.authorization
    }

    pub async fn submit_callback(&self, url: SensitiveLoginUrl) -> Result<(), LoginError> {
        self.input
            .send(url)
            .await
            .map_err(|_| failure("login is no longer waiting").into())
    }

    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// 等待结果可以取消后再等待；持有句柄期间登录仍然有效。
    pub async fn wait(&self) -> Result<ProviderAuthStatus, LoginError> {
        let mut receiver = self.completion.clone();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| failure("login worker failed"))?;
        }
    }
}

impl Drop for VertexLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Pending {
    client_id: Secret,
    client_secret: Secret,
    state: Secret,
    nonce: Secret,
    verifier: Secret,
    redirect: String,
}

impl Pending {
    fn new(credentials: &Credentials, redirect: String) -> Result<Self, LlmError> {
        let Some(format::Credential::Vertex {
            client_id,
            client_secret,
            ..
        }) = credentials.0.providers.get("vertex")
        else {
            return Err(LlmError::Config {
                message: "Vertex OAuth client is not configured; run lattice auth set vertex"
                    .into(),
            });
        };
        if client_id.0.is_empty() || client_secret.0.is_empty() {
            return Err(LlmError::Config {
                message: "Vertex OAuth client is not configured; run lattice auth set vertex"
                    .into(),
            });
        }
        Ok(Self {
            client_id: Secret(client_id.0.clone()),
            client_secret: Secret(client_secret.0.clone()),
            state: oauth::random_secret("Vertex")?,
            nonce: oauth::random_secret("Vertex")?,
            verifier: oauth::random_secret("Vertex")?,
            redirect,
        })
    }

    fn authorization(&self) -> SensitiveLoginUrl {
        let mut url = url::Url::parse(AUTH_URL).expect("固定 Google OAuth 授权地址");
        let challenge = challenge(&self.verifier.0);
        {
            let mut query = url.query_pairs_mut();
            query.extend_pairs([
                ("client_id", self.client_id.0.as_str()),
                ("redirect_uri", self.redirect.as_str()),
                ("response_type", "code"),
                ("scope", REQUESTED_SCOPE),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("state", self.state.0.as_str()),
                ("nonce", self.nonce.0.as_str()),
                ("access_type", "offline"),
                ("prompt", "consent"),
            ]);
        }
        SensitiveLoginUrl::new(url.into())
    }

    fn matches(&self, credentials: &Credentials) -> bool {
        matches!(
            credentials.0.providers.get("vertex"),
            Some(format::Credential::Vertex {
                client_id,
                client_secret,
                ..
            }) if client_id == &self.client_id && client_secret == &self.client_secret
        )
    }

    fn redaction(&self, credentials: &Credentials) -> Redaction {
        let mut redaction = Redaction::new(credentials);
        for value in [
            &self.client_id,
            &self.client_secret,
            &self.state,
            &self.nonce,
            &self.verifier,
        ] {
            redaction.add(&value.0);
        }
        redaction
    }
}

fn parse_callback(
    input: &SensitiveLoginUrl,
    redirect: &str,
    state: &str,
) -> Result<Secret, LlmError> {
    if input.expose().len() > MAX_URL_BYTES || input.expose().chars().any(char::is_control) {
        return Err(invalid_callback("invalid callback URL"));
    }
    let url =
        url::Url::parse(input.expose()).map_err(|_| invalid_callback("invalid callback URL"))?;
    let expected = url::Url::parse(redirect).expect("固定回调地址");
    if input.expose().split('?').next() != Some(redirect)
        || url.origin() != expected.origin()
        || url.path() != expected.path()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid_callback("unexpected callback address"));
    }
    let mut values = BTreeMap::new();
    for pair in url.query().unwrap_or("").split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = oauth::decode(key, invalid_callback)?;
        let value = Secret(oauth::decode(value, invalid_callback)?);
        if values.insert(key, value).is_some() {
            return Err(invalid_callback("duplicate callback parameter"));
        }
    }
    if values.get("state").map(|value| value.0.as_str()) != Some(state) {
        return Err(invalid_callback("state mismatch"));
    }
    if values.contains_key("error") {
        return Err(invalid_callback("authorization was declined or failed"));
    }
    values
        .remove("code")
        .filter(|code| !code.0.is_empty())
        .ok_or_else(|| invalid_callback("missing authorization code"))
}

fn invalid_callback(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("Vertex callback: {reason}"),
    }
}

impl VertexAuth {
    /// 启动临时空闲 loopback 端口（`127.0.0.1:0`）登录；句柄只携带专用交互所需的敏感授权信息。
    pub async fn start_login(&self) -> Result<VertexLogin, LoginError> {
        self.start_login_at(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
    }

    pub(super) async fn start_login_at(
        &self,
        address: SocketAddr,
    ) -> Result<VertexLogin, LoginError> {
        let control = Arc::new(LoginControl::new());
        {
            let mut state = self.0.state.lock().expect("Vertex OAuth 状态锁");
            if state.stopped || state.logins_stopped || state.cleaning != 0 || state.login.is_some()
            {
                return Err(
                    failure("lifecycle is stopping, signing out or already signing in").into(),
                );
            }
            state.login = Some(control.clone());
            state.active += 1;
        }
        let mut startup = CancelOnDrop(Some(control.clone()));
        let (ready, authorization) = oneshot::channel();
        let (input, receiver) = mpsc::channel(1);
        let (completion, result) = watch::channel(None);
        let manager = self.0.clone();
        let worker_control = control.clone();
        tokio::spawn(async move {
            let mut worker = Worker::new(manager.clone(), Work::Login(worker_control.clone()));
            let outcome = manager
                .run_login(&worker_control, address, receiver, ready)
                .await;
            worker.finished = true;
            drop(worker);
            completion.send_replace(Some(outcome));
        });
        let authorization = match authorization.await {
            Ok(url) => url,
            Err(_) => {
                let mut result = result.clone();
                loop {
                    if let Some(outcome) = result.borrow_and_update().clone() {
                        return Err(outcome
                            .err()
                            .unwrap_or_else(|| failure("login startup failed").into()));
                    }
                    result
                        .changed()
                        .await
                        .map_err(|_| failure("login worker failed"))?;
                }
            }
        };
        // 取消责任从准备 future 交给返回的句柄。
        let login = VertexLogin {
            authorization,
            input,
            completion: result,
            control,
        };
        startup.0.take();
        Ok(login)
    }
}

impl Manager {
    async fn run_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        address: SocketAddr,
        mut input: mpsc::Receiver<SensitiveLoginUrl>,
        ready: oneshot::Sender<SensitiveLoginUrl>,
    ) -> Result<ProviderAuthStatus, LoginError> {
        let (credentials, pending, listener) = self.prepare_login(control, address).await?;
        if ready.send(pending.authorization()).is_err() {
            return Err(LoginError::Cancelled);
        }
        let callback = tokio::select! {
            biased;
            _ = control.cancelled() => return Err(LoginError::Cancelled),
            callback = listener.receive() => callback?,
            callback = input.recv() => callback.ok_or(LoginError::Cancelled)?,
        };
        drop(listener);
        drop(input);
        let mut redaction = pending.redaction(&credentials);
        redaction.add(callback.expose());
        let code = parse_callback(&callback, &pending.redirect, &pending.state.0)
            .map_err(|error| redaction.apply(error))?;
        redaction.add(&code.0);
        let exchange = tokio::select! {
            biased;
            _ = control.cancelled() => return Err(LoginError::Cancelled),
            result = self.endpoint.exchange(CodeGrant {
                client_id: &pending.client_id.0,
                client_secret: &pending.client_secret.0,
                code: &code.0,
                verifier: &pending.verifier.0,
                redirect_uri: &pending.redirect,
            }) => result,
        };
        let unverified = match exchange {
            Ok(material) => material,
            Err(ExchangeFailure::InvalidGrant) => {
                // 换码失败不修改 auth.json，保留已有的有效凭据。
                return Err(
                    failure("code exchange returned invalid_grant; start a fresh login").into(),
                );
            }
            Err(ExchangeFailure::Other(error)) => return Err(redaction.apply(error).into()),
        };
        unverified.add_secrets(&mut redaction);
        let (identity, tokens) = tokio::select! {
            biased;
            _ = control.cancelled() => return Err(LoginError::Cancelled),
            result = self.endpoint.verify(unverified, &pending.client_id.0, &pending.nonce.0) => {
                result.map_err(|error| redaction.apply(error))?
            },
        };
        let status = ProviderAuthStatus {
            provider: "vertex".into(),
            availability: crate::Availability::Ready,
            email: Some(identity.email.clone()),
            expires_at: Some(tokens.expires_at.clone()),
        };
        self.save_login(control, &pending, identity, tokens).await?;
        Ok(status)
    }

    async fn prepare_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        address: SocketAddr,
    ) -> Result<(Arc<Credentials>, Pending, Listener), LoginError> {
        let _operation = self.operation.lock().await;
        self.check_login(control)?;
        let credentials = Arc::new(self.load().await.map_err(storage_error)?);
        // 在绑定端口之前先核对 Desktop OAuth client 材料是否已录入。
        if !credentials.vertex_client_configured() {
            return Err(LlmError::Config {
                message: "Vertex OAuth client is not configured; run lattice auth set vertex"
                    .into(),
            }
            .into());
        }
        self.check_login(control)?;
        let listener = Listener::bind(address, "Vertex").await?;
        let pending = Pending::new(&credentials, listener.redirect_uri().into())?;
        Ok((credentials, pending, listener))
    }

    fn check_login(&self, control: &Arc<LoginControl>) -> Result<u64, LoginError> {
        let state = self.state.lock().expect("Vertex OAuth 状态锁");
        if control.is_cancelled()
            || state.stopped
            || state.logins_stopped
            || state.cleaning != 0
            || !state
                .login
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, control))
        {
            return Err(LoginError::Cancelled);
        }
        Ok(state.generation)
    }

    async fn save_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        pending: &Pending,
        identity: format::Account,
        tokens: format::Tokens,
    ) -> Result<(), LoginError> {
        let _operation = self.operation.lock().await;
        self.check_login(control)?;
        let credentials = Arc::new(self.load().await.map_err(storage_error)?);
        if !pending.matches(&credentials) {
            return Err(failure("OAuth client changed during login").into());
        }
        let Some(format::Credential::Vertex {
            project,
            location,
            quota_project,
            ..
        }) = credentials.0.providers.get("vertex")
        else {
            return Err(failure("OAuth client changed during login").into());
        };
        let replacement = format::Credential::Vertex {
            client_id: Secret(pending.client_id.0.clone()),
            client_secret: Secret(pending.client_secret.0.clone()),
            project: project.clone(),
            location: location.clone(),
            quota_project: quota_project.clone(),
            account: Some(identity),
            tokens: Some(tokens),
        };
        self.publish_login(control, credentials, replacement)
            .await
            .map(|_| ())
    }

    async fn publish_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        expected: Arc<Credentials>,
        replacement: format::Credential,
    ) -> Result<Arc<Credentials>, LoginError> {
        let generation = self.check_login(control)?;
        let manager = self.clone();
        let control_write = control.clone();
        let expected_write = expected.clone();
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = manager.before_login_write.lock().unwrap().take() {
                gate();
            }
            manager
                .store
                .replace_vertex(
                    &expected_write,
                    replacement,
                    || {
                        let phase = control_write.publication()?;
                        if manager.check_login(&control_write).ok() != Some(generation) {
                            return Err(UpdateError::Conflict);
                        }
                        Ok(phase)
                    },
                    |phase| {
                        **phase = Phase::Published;
                    },
                )
                .map(Arc::new)
        })
        .await
        .map_err(|_| UpdateError::Storage(AuthError::Internal("login write worker failed")))
        .and_then(|result| result);
        match result {
            Ok(credentials) => {
                self.advance_generation();
                Ok(credentials)
            }
            Err(UpdateError::Conflict) if self.check_login(control).is_err() => {
                Err(LoginError::Cancelled)
            }
            Err(UpdateError::Conflict) => {
                Err(failure("credentials changed during login; start a fresh login").into())
            }
            Err(UpdateError::Storage(error)) => Err(self
                .failed_update(generation, &expected, UpdateError::Storage(error))
                .await
                .into()),
        }
    }
}

#[cfg(test)]
pub(super) fn parse_callback_for_test(
    input: &SensitiveLoginUrl,
    redirect: &str,
    state: &str,
) -> Result<String, LlmError> {
    parse_callback(input, redirect, state).map(|code| code.0.clone())
}
