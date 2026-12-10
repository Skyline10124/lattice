use std::net::{Ipv4Addr, SocketAddr};
#[cfg(test)]
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::endpoint::{CodeGrant, ExchangeFailure};
#[cfg(test)]
use super::oauth::{LOCAL_IO_TIMEOUT, MAX_URL_BYTES};
use super::oauth::{Listener, challenge};
use super::*;
use crate::auth::ProviderAuthStatus;

struct Pending {
    host: Secret,
    client: Option<Secret>,
    subject: Option<Secret>,
    hint: Option<Secret>,
    state: Secret,
    nonce: Secret,
    verifier: Secret,
    redirect: String,
}

impl Pending {
    fn new(credentials: &Credentials, redirect: String) -> Result<Self, LlmError> {
        let Some(format::Credential::Chatgpt {
            host_id,
            client_id,
            account,
            tokens,
        }) = credentials.0.providers.get("chatgpt")
        else {
            return Err(failure("host identity was not saved"));
        };
        Ok(Self {
            host: Secret(host_id.0.clone()),
            client: client_id.as_ref().map(|value| Secret(value.0.clone())),
            subject: account
                .as_ref()
                .map(|value| Secret(value.subject.0.clone())),
            hint: tokens
                .as_ref()
                .map(|value| Secret(value.id_token.0.clone())),
            state: random_secret()?,
            nonce: random_secret()?,
            verifier: random_secret()?,
            redirect,
        })
    }

    fn authorization(&self) -> SensitiveLoginUrl {
        let mut url = url::Url::parse("https://auth.openai.com/api/accounts/authorize")
            .expect("fixed authorization URL");
        let challenge = challenge(&self.verifier.0);
        {
            let mut query = url.query_pairs_mut();
            query.extend_pairs([
                ("response_type", "code"),
                ("redirect_uri", &self.redirect),
                ("resource", "https://api.openai.com/v1"),
                (
                    "scope",
                    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                ),
                ("ext_agent_host_id", &self.host.0),
                ("state", &self.state.0),
                ("nonce", &self.nonce.0),
                ("code_challenge_method", "S256"),
                ("code_challenge", &challenge),
            ]);
            if let Some(client) = &self.client {
                query.append_pair("client_id", &client.0);
                if let Some(hint) = &self.hint {
                    query.append_pair("id_token_hint", &hint.0);
                }
            } else {
                query.append_pair("client_id", "dynamic_agent_client");
                query.append_pair("agent_name_hint", "LATTICE");
            }
        }
        SensitiveLoginUrl::new(url.into())
    }

    fn matches(&self, credentials: &Credentials) -> bool {
        matches!(credentials.0.providers.get("chatgpt"),
            Some(format::Credential::Chatgpt { host_id, client_id, account, .. })
                if host_id == &self.host && client_id.as_ref() == self.client.as_ref()
                    && account.as_ref().map(|account| &account.subject) == self.subject.as_ref())
    }

    fn redaction(&self, credentials: &Credentials) -> Redaction {
        let mut redaction = Redaction::new(credentials);
        for value in [&self.host, &self.state, &self.nonce, &self.verifier] {
            redaction.add(&value.0);
        }
        for value in [&self.client, &self.subject, &self.hint]
            .into_iter()
            .flatten()
        {
            redaction.add(&value.0);
        }
        redaction
    }
}

fn random_secret() -> Result<Secret, LlmError> {
    oauth::random_secret("ChatGPT")
}

struct AuthorizationCode {
    code: Secret,
    client_id: Secret,
}

fn parse_callback(
    input: &SensitiveLoginUrl,
    redirect: &str,
    state: &str,
    saved_client: Option<&str>,
) -> Result<AuthorizationCode, LlmError> {
    let (code, mut values) = oauth::parse_callback(input, redirect, state, invalid_callback)?;
    let returned = values.remove("client_id");
    let client_id = match (saved_client, returned) {
        (Some(saved), None) => Secret(saved.into()),
        (Some(saved), Some(returned)) if returned.0 == saved => returned,
        (Some(_), Some(_)) => return Err(invalid_callback("client ID mismatch")),
        (None, Some(returned)) => returned,
        (None, None) => return Err(invalid_callback("missing issued client ID")),
    };
    if client_id.0.is_empty()
        || client_id.0 == "dynamic_agent_client"
        || client_id.0.chars().any(char::is_control)
    {
        return Err(invalid_callback("invalid issued client ID"));
    }
    Ok(AuthorizationCode { code, client_id })
}

fn invalid_callback(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("ChatGPT callback: {reason}"),
    }
}

impl ChatgptAuth {
    /// 启动固定 loopback 登录；句柄只携带专用交互所需的敏感授权信息。
    pub async fn start_login(&self) -> Result<OAuthLogin, LoginError> {
        self.start_login_at(SocketAddr::from((Ipv4Addr::LOCALHOST, 1455)))
            .await
    }

    async fn start_login_at(&self, address: SocketAddr) -> Result<OAuthLogin, LoginError> {
        let manager = self.0.clone();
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
        let code = parse_callback(
            &callback,
            &pending.redirect,
            &pending.state.0,
            pending.client.as_ref().map(|client| client.0.as_str()),
        )
        .map_err(|error| redaction.apply(error))?;
        redaction.add(&code.code.0);
        redaction.add(&code.client_id.0);
        let exchange = tokio::select! {
            biased;
            _ = control.cancelled() => return Err(LoginError::Cancelled),
            result = self.endpoint.exchange(CodeGrant {
                client_id: &code.client_id.0,
                code: &code.code.0,
                verifier: &pending.verifier.0,
                redirect_uri: &pending.redirect,
            }) => result,
        };
        let unverified = match exchange {
            Ok(material) => material,
            Err(ExchangeFailure::InvalidGrant) => {
                if pending.client.is_none() {
                    self.save_login(
                        control,
                        &pending,
                        format::Credential::Chatgpt {
                            host_id: Secret(pending.host.0.clone()),
                            client_id: Some(code.client_id),
                            account: None,
                            tokens: None,
                        },
                    )
                    .await?;
                }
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
            result = self.endpoint.verify(unverified, &code.client_id.0, &pending.nonce.0) => {
                result.map_err(|error| redaction.apply(error))?
            },
        };
        if pending
            .subject
            .as_ref()
            .is_some_and(|subject| subject != &identity.subject)
        {
            return Err(failure("account mismatch").into());
        }
        let status = ProviderAuthStatus {
            provider: "chatgpt".into(),
            availability: crate::Availability::Ready,
            email: Some(identity.email.clone()),
            expires_at: Some(tokens.expires_at.clone()),
        };
        self.save_login(
            control,
            &pending,
            format::Credential::Chatgpt {
                host_id: Secret(pending.host.0.clone()),
                client_id: Some(code.client_id),
                account: Some(identity),
                tokens: Some(tokens),
            },
        )
        .await?;
        Ok(status)
    }

    async fn prepare_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        address: SocketAddr,
    ) -> Result<(Arc<Credentials>, Pending, Listener), LoginError> {
        let _operation = self.life.operation.lock().await;
        self.life.check_login(control)?;
        let mut credentials = Arc::new(
            self.life
                .load()
                .await
                .map_err(|error| self.life.storage_error(error))?,
        );
        if !credentials.0.providers.contains_key("chatgpt") {
            let replacement = format::Credential::Chatgpt {
                host_id: host_id()?,
                client_id: None,
                account: None,
                tokens: None,
            };
            credentials = self
                .life
                .publish_login(control, credentials, replacement, false)
                .await?;
        }
        self.life.check_login(control)?;
        let listener = Listener::bind(address, "ChatGPT").await?;
        let pending = Pending::new(&credentials, listener.redirect_uri().into())?;
        Ok((credentials, pending, listener))
    }

    async fn save_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        pending: &Pending,
        replacement: format::Credential,
    ) -> Result<(), LoginError> {
        let _operation = self.life.operation.lock().await;
        self.life.check_login(control)?;
        let credentials = Arc::new(
            self.life
                .load()
                .await
                .map_err(|error| self.life.storage_error(error))?,
        );
        if !pending.matches(&credentials) {
            return Err(failure("registration changed during login").into());
        }
        self.life
            .publish_login(control, credentials, replacement, true)
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod callback_tests;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod tests;
