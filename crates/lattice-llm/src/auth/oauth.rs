// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! ChatGPT SIWC 与 Vertex AI OAuth 共用的令牌封装、PKCE、loopback 回调、HTTPS 传输与 OIDC 验签原语。

use std::{
    collections::BTreeMap,
    convert::Infallible,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http_body_util::Full;
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation,
    jwk::{AlgorithmParameters, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse},
};
use reqwest::header::HeaderMap;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    sync::{mpsc, watch},
};
use zeroize::Zeroizing;

use super::{Credentials, MAX_KEY_BYTES, Secret, UpdateError, format};
use crate::{LlmError, transport};

pub(super) type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub(super) const MAX_URL_BYTES: usize = 16_384;
pub(super) const LOCAL_IO_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const OAUTH_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_OAUTH_RESPONSE_BYTES: usize = 1_048_576;

/// 只在专用登录交互中借用，不进入 Debug、状态或通用序列化。
pub struct SensitiveLoginUrl(Secret);

impl SensitiveLoginUrl {
    pub fn new(url: String) -> Self {
        Self(Secret(url))
    }

    pub fn expose(&self) -> &str {
        &self.0.0
    }
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum LoginError {
    #[error("OAuth login cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(#[from] LlmError),
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RevocationStatus {
    Confirmed,
    Unconfirmed,
    NotNeeded,
}

/// 只在请求网关内部使用；不提供 Debug 或序列化。
pub(crate) struct OAuthAccessToken {
    provider_label: &'static str,
    token: Zeroizing<String>,
    pub(crate) credentials: Arc<Credentials>,
    pub(super) generation: u64,
}

impl OAuthAccessToken {
    pub(super) fn new(
        provider_label: &'static str,
        token: &str,
        credentials: Arc<Credentials>,
        generation: u64,
    ) -> Self {
        Self {
            provider_label,
            token: Zeroizing::new(token.to_owned()),
            credentials,
            generation,
        }
    }

    pub(crate) fn authorization(&self) -> Result<reqwest::header::HeaderValue, LlmError> {
        let value = Zeroizing::new(format!("Bearer {}", self.token.as_str()));
        let mut header =
            reqwest::header::HeaderValue::from_str(&value).map_err(|_| LlmError::Credential {
                message: format!("{}: invalid access token in auth.json", self.provider_label),
            })?;
        header.set_sensitive(true);
        Ok(header)
    }
}

pub(super) fn valid_access_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_KEY_BYTES
        && !token.chars().any(|c| c.is_control() || c.is_whitespace())
        && reqwest::header::HeaderValue::from_str(token).is_ok()
}

pub(super) struct Redaction(Vec<Secret>);

impl Redaction {
    pub(super) fn new(credentials: &Credentials) -> Self {
        Self(
            credentials
                .0
                .values()
                .into_iter()
                .map(|value| Secret(value.to_owned()))
                .collect(),
        )
    }

    pub(super) fn add(&mut self, value: &str) {
        self.0.push(Secret(value.to_owned()));
    }

    pub(super) fn apply(&self, error: LlmError) -> LlmError {
        let redactor = lattice_redact::Redactor::new(
            self.0.iter().map(|value| value.0.as_str()),
            lattice_redact::KnownSecretPolicy::AnyNonEmpty,
            lattice_redact::ShapePolicy::Full,
        );
        crate::client::redact_error_with(error, |message| {
            redactor.redact_diagnostic(message, crate::transport::MAX_DIAGNOSTIC_CHARS)
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Phase {
    Pending,
    Cancelled,
    Published,
}

pub(super) struct LoginControl {
    phase: Mutex<Phase>,
    cancellation: watch::Sender<bool>,
}

impl LoginControl {
    pub(super) fn new() -> Self {
        Self {
            phase: Mutex::new(Phase::Pending),
            cancellation: watch::channel(false).0,
        }
    }

    pub(super) fn cancel(&self) {
        let mut phase = self.phase.lock().expect("登录提交点锁");
        if *phase == Phase::Pending {
            *phase = Phase::Cancelled;
            self.cancellation.send_replace(true);
        }
    }

    pub(super) async fn cancelled(&self) {
        let mut receiver = self.cancellation.subscribe();
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *self.cancellation.borrow()
    }

    pub(super) fn publication(&self) -> Result<MutexGuard<'_, Phase>, UpdateError> {
        let phase = self.phase.lock().expect("登录提交点锁");
        if *phase != Phase::Pending {
            return Err(UpdateError::Conflict);
        }
        Ok(phase)
    }
}

pub(super) struct CancelOnDrop(pub(super) Option<Arc<LoginControl>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(control) = &self.0 {
            control.cancel();
        }
    }
}

pub(super) fn random_secret(provider_label: &str) -> Result<Secret, LlmError> {
    let mut bytes = Zeroizing::new([0; 32]);
    getrandom::fill(&mut *bytes).map_err(|_| LlmError::Credential {
        message: format!("{provider_label} login: system randomness unavailable"),
    })?;
    Ok(Secret(URL_SAFE_NO_PAD.encode(bytes.as_slice())))
}

pub(super) fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn decode(value: &str, invalid_callback: impl Fn(&str) -> LlmError) -> Result<String, LlmError> {
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && (bytes.get(index + 1).is_none_or(|b| !b.is_ascii_hexdigit())
                || bytes.get(index + 2).is_none_or(|b| !b.is_ascii_hexdigit()))
        {
            return Err(invalid_callback("invalid callback encoding"));
        }
    }
    let value = Zeroizing::new(value.replace('+', " "));
    urlencoding::decode(&value)
        .map(|value| value.into_owned())
        .map_err(|_| invalid_callback("invalid callback encoding"))
}

/// 校验回调地址、参数唯一性、`state` 与授权错误，返回授权码与其余参数。
pub(super) fn parse_callback(
    input: &SensitiveLoginUrl,
    redirect: &str,
    state: &str,
    invalid_callback: impl Fn(&str) -> LlmError,
) -> Result<(Secret, BTreeMap<String, Secret>), LlmError> {
    if input.expose().len() > MAX_URL_BYTES || input.expose().chars().any(char::is_control) {
        return Err(invalid_callback("invalid callback URL"));
    }
    let url =
        url::Url::parse(input.expose()).map_err(|_| invalid_callback("invalid callback URL"))?;
    let expected = url::Url::parse(redirect).expect("fixed callback URL");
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
        let key = decode(key, &invalid_callback)?;
        let value = Secret(decode(value, &invalid_callback)?);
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
    let code = values
        .remove("code")
        .filter(|code| !code.0.is_empty())
        .ok_or_else(|| invalid_callback("missing authorization code"))?;
    Ok((code, values))
}

/// `expires_in` 秒后的 RFC 3339 到期时间；非正数或溢出时为 `None`。
pub(super) fn token_expiry(expires_in: u64, now: DateTime<Utc>) -> Option<String> {
    let seconds = i64::try_from(expires_in)
        .ok()
        .and_then(chrono::TimeDelta::try_seconds)
        .filter(|duration| *duration > chrono::TimeDelta::zero())?;
    now.checked_add_signed(seconds).map(|at| at.to_rfc3339())
}

pub(super) struct Listener {
    pub(super) listener: TcpListener,
    redirect: String,
    pub(super) authority: String,
    provider_label: &'static str,
    #[cfg(test)]
    pub(super) accepted: Arc<tokio::sync::Notify>,
}

impl Listener {
    pub(super) async fn bind(
        address: SocketAddr,
        provider_label: &'static str,
    ) -> Result<Self, LlmError> {
        let listener = TcpListener::bind(address)
            .await
            .map_err(|error| LlmError::Config {
                message: format!(
                    "{provider_label} callback cannot bind 127.0.0.1:{} ({:?})",
                    address.port(),
                    error.kind()
                ),
            })?;
        let port = listener
            .local_addr()
            .map_err(|_| LlmError::Credential {
                message: format!("{provider_label} callback: cannot inspect listener"),
            })?
            .port();
        let authority = format!("127.0.0.1:{port}");
        Ok(Self {
            listener,
            redirect: format!("http://{authority}/auth/callback"),
            authority,
            provider_label,
            #[cfg(test)]
            accepted: Default::default(),
        })
    }

    pub(super) fn redirect_uri(&self) -> &str {
        &self.redirect
    }

    pub(super) async fn receive(&self) -> Result<SensitiveLoginUrl, LlmError> {
        loop {
            let (stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|_| LlmError::Credential {
                    message: format!("{} callback: listener failed", self.provider_label),
                })?;
            #[cfg(test)]
            self.accepted.notify_one();
            let (sender, mut receiver) = mpsc::channel(1);
            let authority = &self.authority;
            let service = service_fn(|request| {
                let result = response(request, authority, &sender);
                async move { Ok::<_, Infallible>(result) }
            });
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .keep_alive(false)
                .max_headers(32)
                .max_buf_size(MAX_URL_BYTES);
            // hyper 先解析完整头再检查缓冲上限，因此另设包含请求行的读取预算。
            let (read, write) = stream.into_split();
            let stream = tokio::io::join(read.take(MAX_URL_BYTES as u64), write);
            // 取消 receive 会同时释放已经接受但尚未读完请求的连接。
            let _ = tokio::time::timeout(
                LOCAL_IO_TIMEOUT,
                builder.serve_connection(TokioIo::new(stream), service),
            )
            .await;
            if let Ok(url) = receiver.try_recv() {
                return Ok(url);
            }
        }
    }
}

fn response(
    request: Request<Incoming>,
    authority: &str,
    sender: &mpsc::Sender<SensitiveLoginUrl>,
) -> Response<Full<Bytes>> {
    let mut status = StatusCode::OK;
    let mut text = "已收到登录回调，请返回终端查看结果。";
    if request.uri().path() != "/auth/callback" {
        status = StatusCode::NOT_FOUND;
    } else if request.method() != Method::GET {
        status = StatusCode::METHOD_NOT_ALLOWED;
    } else {
        let hosts = request.headers().get_all("host");
        let mut hosts = hosts.iter();
        let valid_host = hosts.next().and_then(|host| host.to_str().ok()) == Some(authority)
            && hosts.next().is_none();
        let valid_uri = request
            .uri()
            .scheme_str()
            .is_none_or(|scheme| scheme == "http")
            && request
                .uri()
                .authority()
                .is_none_or(|value| value.as_str() == authority);
        let has_body = request.headers().contains_key("transfer-encoding")
            || request
                .headers()
                .get("content-length")
                .is_some_and(|value| value != "0");
        let path = request
            .uri()
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("");
        if !valid_host
            || !valid_uri
            || has_body
            || path.len() > MAX_URL_BYTES
            || sender
                .try_send(SensitiveLoginUrl::new(format!("http://{authority}{path}")))
                .is_err()
        {
            status = StatusCode::BAD_REQUEST;
        }
    }
    if status != StatusCode::OK {
        text = "登录回调无效，请返回终端查看结果。";
    }
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Cache-Control", "no-store")
        .header("Connection", "close")
        .body(Full::new(Bytes::from_static(text.as_bytes())))
        .expect("static callback response")
}

pub(super) struct HttpReply {
    pub(super) status: u16,
    pub(super) headers: HeaderMap,
    pub(super) body: Zeroizing<Vec<u8>>,
}

pub(super) fn encoded_form(pairs: &[(&str, &str)]) -> Zeroizing<Vec<u8>> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.extend_pairs(pairs.iter().copied());
    Zeroizing::new(form.finish().into_bytes())
}

pub(super) fn oauth_configuration_error(provider_label: &str, message: &str) -> LlmError {
    LlmError::Config {
        message: format!("{provider_label} OAuth: {message}"),
    }
}

pub(super) fn oauth_invalid_response_error(provider_label: &str, message: &str) -> LlmError {
    LlmError::Other(format!("{provider_label} OAuth failed: {message}"))
}

pub(super) fn oauth_timeout_error(provider_label: &str) -> LlmError {
    LlmError::Timeout {
        message: format!("{provider_label} OAuth did not finish within 30 seconds"),
    }
}

pub(super) fn oauth_phase_error(provider_label: &str, error: LlmError, phase: &str) -> LlmError {
    crate::client::redact_error_with(error, |message| {
        format!("{provider_label} {phase}: {message}")
    })
}

fn oauth_network_error(provider_label: &str, error: reqwest::Error) -> LlmError {
    if error.is_timeout() {
        oauth_timeout_error(provider_label)
    } else {
        LlmError::Transport {
            message: format!("{provider_label} OAuth network request failed"),
            retryable: error.is_connect() || error.is_request() || error.is_body(),
        }
    }
}

/// 统一执行 OAuth HTTPS 请求：沿用网关 TLS 根、公网地址固定、禁代理、禁重定向与 1 MiB 上限。
pub(super) async fn oauth_http_request(
    roots: &[reqwest::Certificate],
    url: &str,
    form: Option<Zeroizing<Vec<u8>>>,
    provider_label: &'static str,
) -> Result<HttpReply, LlmError> {
    tokio::time::timeout(OAUTH_TIMEOUT, async {
        let roots = roots.to_vec();
        let address = url.to_owned();
        let client = tokio::task::spawn_blocking(move || {
            if roots.is_empty() {
                return Err(oauth_configuration_error(
                    provider_label,
                    "no usable TLS root certificates",
                ));
            }
            let builder = reqwest::Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .tls_certs_only(roots)
                .timeout(OAUTH_TIMEOUT)
                .connect_timeout(OAUTH_TIMEOUT)
                .read_timeout(OAUTH_TIMEOUT)
                .user_agent(transport::user_agent(None));
            crate::client::pin_http_client(&address, builder)
                .map_err(|error| match error {
                    net_guard::NetGuardError::Config { .. } => oauth_configuration_error(
                        provider_label,
                        "OAuth network policy rejected the endpoint",
                    ),
                    net_guard::NetGuardError::Dns { .. } => LlmError::Transport {
                        message: format!("{provider_label} OAuth DNS resolution failed"),
                        retryable: true,
                    },
                })?
                .build()
                .map_err(|_| {
                    oauth_configuration_error(provider_label, "cannot build OAuth HTTP client")
                })
        })
        .await
        .map_err(|_| oauth_configuration_error(provider_label, "OAuth client worker failed"))??;
        let request = match form {
            Some(form) => client
                .post(url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(bytes::Bytes::from_owner(form)),
            None => client.get(url),
        };
        let response = request
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| oauth_network_error(provider_label, error))?;
        read_reply(response, provider_label).await
    })
    .await
    .map_err(|_| oauth_timeout_error(provider_label))?
}

pub(super) async fn read_reply(
    mut response: reqwest::Response,
    provider_label: &str,
) -> Result<HttpReply, LlmError> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    if response
        .content_length()
        .is_some_and(|n| n > MAX_OAUTH_RESPONSE_BYTES as u64)
    {
        return Err(oauth_invalid_response_error(
            provider_label,
            "response exceeds 1 MiB",
        ));
    }
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            oauth_timeout_error(provider_label)
        } else {
            LlmError::Transport {
                message: format!("{provider_label} OAuth response body could not be read"),
                retryable: true,
            }
        }
    })? {
        if chunk.len() > MAX_OAUTH_RESPONSE_BYTES - body.len() {
            return Err(oauth_invalid_response_error(
                provider_label,
                "response exceeds 1 MiB",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HttpReply {
        status,
        headers,
        body,
    })
}

pub(super) fn verify_id_token_with_keys(
    token: &str,
    issuers: &[&str],
    client_id: &str,
    nonce: &str,
    kid: &str,
    keys: &JwkSet,
    invalid_identity: impl Fn(&str) -> LlmError,
) -> Result<format::Account, LlmError> {
    let mut matching = keys
        .keys
        .iter()
        .filter(|key| key.common.key_id.as_deref() == Some(kid));
    let key = matching
        .next()
        .ok_or_else(|| invalid_identity("unknown key ID"))?;
    if matching.next().is_some() {
        return Err(invalid_identity("ambiguous key ID"));
    }
    validate_identity_key(key, &invalid_identity)?;
    let decoding = DecodingKey::from_jwk(key).map_err(|_| invalid_identity("invalid RSA key"))?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = 5;
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["iss", "aud", "sub", "exp"]);
    validation.set_issuer(issuers);
    validation.set_audience(&[client_id]);
    let claims = jsonwebtoken::decode::<Claims>(token, &decoding, &validation)
        .map_err(|_| invalid_identity("signature or claims validation failed"))?
        .claims;
    if claims.sub.0.is_empty() || claims.email.is_empty() || claims.nonce.0 != nonce {
        return Err(invalid_identity("invalid identity or nonce"));
    }
    Ok(format::Account {
        subject: claims.sub,
        email: claims.email,
    })
}

fn validate_identity_key(
    key: &Jwk,
    invalid_identity: impl Fn(&str) -> LlmError,
) -> Result<(), LlmError> {
    if !matches!(key.algorithm, AlgorithmParameters::RSA(_))
        || key
            .common
            .key_algorithm
            .is_some_and(|alg| alg != KeyAlgorithm::RS256)
        || key
            .common
            .public_key_use
            .as_ref()
            .is_some_and(|usage| *usage != PublicKeyUse::Signature)
        || key
            .common
            .key_operations
            .as_ref()
            .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
    {
        return Err(invalid_identity("key is not an RS256 signing key"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Claims {
    #[serde(rename = "iss")]
    _issuer: Secret,
    sub: Secret,
    nonce: Secret,
    email: String,
    #[serde(rename = "exp")]
    _expiry: u64,
    #[serde(rename = "nbf", default)]
    _not_before: Option<u64>,
}
