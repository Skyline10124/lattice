// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Google Desktop OAuth PKCE 登录状态机：临时 loopback 端口监听、回调核验、换码、验签与提交点守卫。

use std::net::{Ipv4Addr, SocketAddr};

use super::endpoint::{CodeGrant, ExchangeFailure};
use super::oauth::{Listener, challenge};
use super::*;
use crate::auth::ProviderAuthStatus;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const REQUESTED_SCOPE: &str =
    "openid email https://www.googleapis.com/auth/cloud-platform.read-only";

struct Pending {
    client_id: Secret,
    client_secret: Secret,
    state: Secret,
    nonce: Secret,
    verifier: Secret,
    redirect: String,
}

impl Pending {
    fn new(client_id: &Secret, client_secret: &Secret, redirect: String) -> Result<Self, LlmError> {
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
    oauth::parse_callback(input, redirect, state, invalid_callback).map(|(code, _)| code)
}

fn invalid_callback(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("Vertex callback: {reason}"),
    }
}

impl VertexAuth {
    /// 启动临时空闲 loopback 端口（`127.0.0.1:0`）登录；句柄只携带专用交互所需的敏感授权信息。
    pub async fn start_login(&self) -> Result<OAuthLogin, LoginError> {
        let manager = self.0.clone();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        self.0
            .life
            .start_login(move |control, input, ready| {
                Box::pin(async move { manager.run_login(&control, address, input, ready).await })
            })
            .await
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
        let _operation = self.life.operation.lock().await;
        self.life.check_login(control)?;
        let credentials = Arc::new(
            self.life
                .load()
                .await
                .map_err(|error| self.life.storage_error(error))?,
        );
        // 在绑定端口之前先核对 Desktop OAuth client 材料是否已录入。
        let Some(format::Credential::Vertex {
            client_id,
            client_secret,
            ..
        }) = credentials.0.providers.get("vertex")
        else {
            return Err(LlmError::Config {
                message: "Vertex OAuth client is not configured; run lattice auth set vertex"
                    .into(),
            }
            .into());
        };
        self.life.check_login(control)?;
        let listener = Listener::bind(address, "Vertex").await?;
        let pending = Pending::new(client_id, client_secret, listener.redirect_uri().into())?;
        Ok((credentials, pending, listener))
    }

    async fn save_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        pending: &Pending,
        identity: format::Account,
        tokens: format::Tokens,
    ) -> Result<(), LoginError> {
        let _operation = self.life.operation.lock().await;
        self.life.check_login(control)?;
        let credentials = Arc::new(
            self.life
                .load()
                .await
                .map_err(|error| self.life.storage_error(error))?,
        );
        let Some(format::Credential::Vertex {
            client_id,
            client_secret,
            project,
            location,
            quota_project,
            ..
        }) = credentials.0.providers.get("vertex")
        else {
            return Err(failure("OAuth client changed during login").into());
        };
        if client_id != &pending.client_id || client_secret != &pending.client_secret {
            return Err(failure("OAuth client changed during login").into());
        }
        let replacement = format::Credential::Vertex {
            client_id: Secret(client_id.0.clone()),
            client_secret: Secret(client_secret.0.clone()),
            project: project.clone(),
            location: location.clone(),
            quota_project: quota_project.clone(),
            account: Some(identity),
            tokens: Some(tokens),
        };
        self.life
            .publish_login(control, credentials, replacement, true)
            .await
            .map(|_| ())
    }
}
