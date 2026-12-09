// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Google Desktop OAuth 换码、刷新、JWKS 验签与单次撤销端点客户端。

use std::future::Future;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use jsonwebtoken::{Algorithm, jwk::JwkSet};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{
    Clock, Redaction, Secret, format, has_cloud_scope,
    oauth::{
        HttpReply, OAUTH_TIMEOUT, encoded_form, oauth_http_request, oauth_invalid_response_error,
        oauth_phase_error, oauth_timeout_error, verify_id_token_with_keys,
    },
    valid_access_token,
};
use crate::{LlmError, transport};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const ISSUERS: &[&str] = &["https://accounts.google.com", "accounts.google.com"];

pub struct CodeGrant<'a> {
    pub client_id: &'a str,
    pub client_secret: &'a str,
    pub code: &'a str,
    pub verifier: &'a str,
    pub redirect_uri: &'a str,
}

/// 字段保持私有，使未验签 token 只能交给 verify 或加入脱敏集合，不能直接保存。
pub struct UnverifiedLogin {
    pub(super) tokens: format::Tokens,
}

impl UnverifiedLogin {
    pub(super) fn add_secrets(&self, redaction: &mut Redaction) {
        redaction.add(&self.tokens.access_token.0);
        redaction.add(&self.tokens.refresh_token.0);
        redaction.add(&self.tokens.id_token.0);
    }
}

pub enum ExchangeFailure {
    InvalidGrant,
    Other(LlmError),
}

pub enum RefreshFailure {
    InvalidToken(&'static str),
    Other(LlmError),
}

pub trait VertexTokenEndpoint: Send + Sync {
    fn exchange<'a>(
        &'a self,
        grant: CodeGrant<'a>,
    ) -> BoxFuture<'a, Result<UnverifiedLogin, ExchangeFailure>>;

    fn verify<'a>(
        &'a self,
        login: UnverifiedLogin,
        client_id: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<(format::Account, format::Tokens), LlmError>>;

    fn refresh<'a>(
        &'a self,
        client_id: &'a str,
        client_secret: &'a str,
        previous: &'a format::Tokens,
    ) -> BoxFuture<'a, Result<format::Tokens, RefreshFailure>>;

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> BoxFuture<'a, Result<(), LlmError>>;
}

pub(super) struct HttpVertexTokenEndpoint {
    roots: Vec<reqwest::Certificate>,
    clock: Clock,
}

impl HttpVertexTokenEndpoint {
    pub(super) fn new(roots: Vec<reqwest::Certificate>, clock: Clock) -> Self {
        Self { roots, clock }
    }

    async fn request(
        &self,
        url: &str,
        form: Option<Zeroizing<Vec<u8>>>,
    ) -> Result<HttpReply, LlmError> {
        oauth_http_request(&self.roots, url, form, "Vertex").await
    }

    fn jwks(&self) -> BoxFuture<'_, Result<JwkSet, LlmError>> {
        Box::pin(async move {
            let response = self
                .request(JWKS_URL, None)
                .await
                .map_err(|error| phase_error(error, "JWKS retrieval"))?;
            if response.status != 200 {
                return Err(endpoint_error(
                    &response,
                    "JWKS retrieval",
                    None,
                    (self.clock)(),
                ));
            }
            serde_json::from_slice(&response.body)
                .map_err(|_| invalid_response("invalid JWKS document"))
        })
    }
}

impl VertexTokenEndpoint for HttpVertexTokenEndpoint {
    fn exchange<'a>(
        &'a self,
        grant: CodeGrant<'a>,
    ) -> BoxFuture<'a, Result<UnverifiedLogin, ExchangeFailure>> {
        Box::pin(async move {
            let response = self
                .request(TOKEN_URL, Some(code_form(&grant)))
                .await
                .map_err(|error| ExchangeFailure::Other(phase_error(error, "code exchange")))?;
            exchange_reply(&response, (self.clock)())
        })
    }

    fn verify<'a>(
        &'a self,
        login: UnverifiedLogin,
        client_id: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<(format::Account, format::Tokens), LlmError>> {
        Box::pin(async move { verify_login(login, client_id, nonce, || self.jwks()).await })
    }

    fn refresh<'a>(
        &'a self,
        client_id: &'a str,
        client_secret: &'a str,
        previous: &'a format::Tokens,
    ) -> BoxFuture<'a, Result<format::Tokens, RefreshFailure>> {
        Box::pin(async move {
            let response = self
                .request(
                    TOKEN_URL,
                    Some(refresh_form(
                        client_id,
                        client_secret,
                        &previous.refresh_token.0,
                    )),
                )
                .await
                .map_err(|error| RefreshFailure::Other(phase_error(error, "token refresh")))?;
            refresh_reply(&response, previous, (self.clock)())
        })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> BoxFuture<'a, Result<(), LlmError>> {
        Box::pin(async move {
            tokio::time::timeout(OAUTH_TIMEOUT, async {
                let reply = self
                    .request(REVOKE_URL, Some(revocation_form(refresh_token)))
                    .await?;
                confirm_revocation(reply.status)
            })
            .await
            .map_err(|_| timeout_error())?
        })
    }
}

fn code_form(grant: &CodeGrant<'_>) -> Zeroizing<Vec<u8>> {
    encoded_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", grant.client_id),
        ("client_secret", grant.client_secret),
        ("code", grant.code),
        ("code_verifier", grant.verifier),
        ("redirect_uri", grant.redirect_uri),
    ])
}

fn refresh_form(client_id: &str, client_secret: &str, refresh_token: &str) -> Zeroizing<Vec<u8>> {
    encoded_form(&[
        ("grant_type", "refresh_token"),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh_token),
    ])
}

fn revocation_form(refresh_token: &str) -> Zeroizing<Vec<u8>> {
    encoded_form(&[("token", refresh_token)])
}

/// Google `/revoke` 成功时通常返回 HTTP 200 与 `{}` JSON 正文，只要状态码为 200 即确认已撤销。
fn confirm_revocation(status: u16) -> Result<(), LlmError> {
    if status == 200 {
        Ok(())
    } else {
        Err(invalid_response("remote revocation was not confirmed"))
    }
}

fn parse_expiry(expires_in: u64, now: DateTime<Utc>) -> Result<String, LlmError> {
    let seconds = i64::try_from(expires_in)
        .ok()
        .and_then(chrono::TimeDelta::try_seconds)
        .filter(|duration| *duration > chrono::TimeDelta::zero());
    let expires_at = seconds
        .and_then(|duration| now.checked_add_signed(duration))
        .ok_or_else(|| invalid_response("invalid token expiry"))?;
    Ok(expires_at.to_rfc3339())
}

fn parse_login_token(body: &[u8], now: DateTime<Utc>) -> Result<format::Tokens, LlmError> {
    #[derive(Deserialize)]
    struct Reply {
        access_token: Secret,
        refresh_token: Secret,
        id_token: Secret,
        token_type: String,
        expires_in: u64,
        scope: String,
    }
    let reply: Reply =
        serde_json::from_slice(body).map_err(|_| invalid_response("invalid token response"))?;
    let expires_at = parse_expiry(reply.expires_in, now)?;
    let scopes: Vec<String> = reply.scope.split_whitespace().map(str::to_owned).collect();
    if !reply.token_type.eq_ignore_ascii_case("bearer")
        || !valid_access_token(&reply.access_token.0)
        || reply.refresh_token.0.is_empty()
        || reply.refresh_token.0.chars().any(char::is_control)
        || reply.id_token.0.is_empty()
        || reply.id_token.0.chars().any(char::is_control)
        || !has_cloud_scope(&scopes)
    {
        return Err(invalid_response(
            "invalid token material or missing cloud permission",
        ));
    }
    Ok(format::Tokens {
        access_token: reply.access_token,
        refresh_token: reply.refresh_token,
        id_token: reply.id_token,
        expires_at,
        scopes,
    })
}

fn parse_refresh_token(
    body: &[u8],
    previous: &format::Tokens,
    now: DateTime<Utc>,
) -> Result<format::Tokens, LlmError> {
    // Google 刷新响应通常省略 refresh_token 与 scope，且不替换登录时验证保存的 id_token。
    #[derive(Deserialize)]
    struct Reply {
        access_token: Secret,
        #[serde(default)]
        refresh_token: Option<Secret>,
        token_type: String,
        expires_in: u64,
        #[serde(default)]
        scope: Option<String>,
    }
    let reply: Reply =
        serde_json::from_slice(body).map_err(|_| invalid_response("invalid token response"))?;
    let expires_at = parse_expiry(reply.expires_in, now)?;
    let refresh_token = match reply.refresh_token {
        Some(token) => {
            if token.0.is_empty() || token.0.chars().any(char::is_control) {
                return Err(invalid_response(
                    "invalid refresh token in refresh response",
                ));
            }
            token
        }
        None => Secret(previous.refresh_token.0.clone()),
    };
    let scopes = match reply.scope {
        Some(scope) => {
            let parsed: Vec<String> = scope.split_whitespace().map(str::to_owned).collect();
            if !has_cloud_scope(&parsed) {
                return Err(invalid_response(
                    "invalid token material or missing cloud permission",
                ));
            }
            parsed
        }
        None => previous.scopes.clone(),
    };
    if !reply.token_type.eq_ignore_ascii_case("bearer")
        || !valid_access_token(&reply.access_token.0)
    {
        return Err(invalid_response(
            "invalid token material or missing cloud permission",
        ));
    }
    Ok(format::Tokens {
        access_token: reply.access_token,
        refresh_token,
        id_token: Secret(previous.id_token.0.clone()),
        expires_at,
        scopes,
    })
}

fn oauth_code(body: &[u8]) -> Option<&'static str> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Code {
        Plain(Secret),
        Object { code: Secret },
    }
    #[derive(Deserialize)]
    struct ErrorReply {
        error: Code,
    }
    let parsed: Option<ErrorReply> = serde_json::from_slice(body).ok();
    let code = parsed.as_ref().map(|reply| match &reply.error {
        Code::Plain(code) | Code::Object { code } => code.0.as_str(),
    });
    match code {
        Some("invalid_grant") => Some("invalid_grant"),
        Some("invalid_refresh_token") => Some("invalid_refresh_token"),
        Some("token_expired") => Some("token_expired"),
        Some("refresh_token_expired") => Some("refresh_token_expired"),
        Some("invalid_client") => Some("invalid_client"),
        Some("unauthorized_client") => Some("unauthorized_client"),
        _ => None,
    }
}

fn is_client_error(code: Option<&'static str>) -> Option<&'static str> {
    code.filter(|code| matches!(*code, "invalid_client" | "unauthorized_client"))
}

fn refresh_error(reply: &HttpReply, now: DateTime<Utc>) -> RefreshFailure {
    let code = oauth_code(&reply.body);
    let client_error = is_client_error(code);
    if client_error.is_none()
        && let Some(code) = code
    {
        return RefreshFailure::InvalidToken(code);
    }
    RefreshFailure::Other(endpoint_error(reply, "token refresh", client_error, now))
}

fn endpoint_error(
    reply: &HttpReply,
    action: &str,
    client_error: Option<&'static str>,
    now: DateTime<Utc>,
) -> LlmError {
    let mut message = format!("Vertex {action} failed: HTTP {}", reply.status);
    if let Some(code) = client_error {
        message.push_str(&format!(" {code}; run lattice auth set vertex"));
    }
    if let Some(id) = transport::provider_request_id(&reply.headers) {
        message.push_str("; request_id=");
        message.push_str(&id);
    }
    LlmError::ProviderHttp {
        status_code: reply.status,
        message,
        retryable: client_error.is_none()
            && (reply.status >= 500 || matches!(reply.status, 408 | 409 | 429)),
        retry_after: transport::retry_after(&reply.headers, now.into()),
    }
}

fn phase_error(error: LlmError, phase: &str) -> LlmError {
    oauth_phase_error("Vertex", error, phase)
}

fn invalid_response(message: &str) -> LlmError {
    oauth_invalid_response_error("Vertex", message)
}

fn timeout_error() -> LlmError {
    oauth_timeout_error("Vertex")
}

fn exchange_reply(
    response: &HttpReply,
    now: DateTime<Utc>,
) -> Result<UnverifiedLogin, ExchangeFailure> {
    if response.status != 200 {
        let code = oauth_code(&response.body);
        if code == Some("invalid_grant") {
            return Err(ExchangeFailure::InvalidGrant);
        }
        return Err(ExchangeFailure::Other(endpoint_error(
            response,
            "code exchange",
            is_client_error(code),
            now,
        )));
    }
    parse_login_token(&response.body, now)
        .map(|tokens| UnverifiedLogin { tokens })
        .map_err(|error| ExchangeFailure::Other(phase_error(error, "code exchange")))
}

fn refresh_reply(
    response: &HttpReply,
    previous: &format::Tokens,
    now: DateTime<Utc>,
) -> Result<format::Tokens, RefreshFailure> {
    if response.status != 200 {
        return Err(refresh_error(response, now));
    }
    parse_refresh_token(&response.body, previous, now)
        .map_err(|error| RefreshFailure::Other(phase_error(error, "token refresh")))
}

async fn verify_login<F, Fut>(
    login: UnverifiedLogin,
    client_id: &str,
    nonce: &str,
    jwks: F,
) -> Result<(format::Account, format::Tokens), LlmError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<JwkSet, LlmError>>,
{
    let identity = verify(&login.tokens.id_token.0, client_id, nonce, jwks).await?;
    Ok((identity, login.tokens))
}

async fn verify<F, Fut>(
    token: &str,
    client_id: &str,
    nonce: &str,
    mut jwks: F,
) -> Result<format::Account, LlmError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<JwkSet, LlmError>>,
{
    let header =
        jsonwebtoken::decode_header(token).map_err(|_| invalid_identity("invalid JWT header"))?;
    if header.alg != Algorithm::RS256 {
        return Err(invalid_identity("only RS256 ID tokens are accepted"));
    }
    let kid = header
        .kid
        .filter(|kid| !kid.is_empty())
        .ok_or_else(|| invalid_identity("missing key ID"))?;
    let mut keys = jwks().await?;
    if !keys
        .keys
        .iter()
        .any(|key| key.common.key_id.as_deref() == Some(&kid))
    {
        keys = jwks().await?;
    }
    verify_with_keys(token, client_id, nonce, &kid, &keys)
}

fn verify_with_keys(
    token: &str,
    client_id: &str,
    nonce: &str,
    kid: &str,
    keys: &JwkSet,
) -> Result<format::Account, LlmError> {
    verify_id_token_with_keys(
        token,
        ISSUERS,
        client_id,
        nonce,
        kid,
        keys,
        invalid_identity,
    )
}

fn invalid_identity(reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("Vertex ID token: {reason}"),
    }
}

#[cfg(test)]
pub(super) mod test_helpers {
    use super::*;
    use reqwest::header::HeaderMap;

    pub(in crate::auth::vertex) fn parse_exchange_json(
        body: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<UnverifiedLogin, ExchangeFailure> {
        let reply = HttpReply {
            status: 200,
            headers: HeaderMap::new(),
            body: Zeroizing::new(serde_json::to_vec(body).unwrap()),
        };
        exchange_reply(&reply, now)
    }

    pub(in crate::auth::vertex) fn parse_exchange_status(
        status: u16,
        body: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<UnverifiedLogin, ExchangeFailure> {
        let reply = HttpReply {
            status,
            headers: HeaderMap::new(),
            body: Zeroizing::new(serde_json::to_vec(body).unwrap()),
        };
        exchange_reply(&reply, now)
    }

    pub(in crate::auth::vertex) fn parse_refresh_status(
        status: u16,
        body: &serde_json::Value,
        previous: &format::Tokens,
        now: DateTime<Utc>,
    ) -> Result<format::Tokens, RefreshFailure> {
        let reply = HttpReply {
            status,
            headers: HeaderMap::new(),
            body: Zeroizing::new(serde_json::to_vec(body).unwrap()),
        };
        refresh_reply(&reply, previous, now)
    }

    pub(in crate::auth::vertex) fn check_revocation(status: u16) -> Result<(), LlmError> {
        confirm_revocation(status)
    }

    pub(in crate::auth::vertex) fn build_code_form(grant: &CodeGrant<'_>) -> Zeroizing<Vec<u8>> {
        code_form(grant)
    }

    pub(in crate::auth::vertex) fn build_refresh_form(
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
    ) -> Zeroizing<Vec<u8>> {
        refresh_form(client_id, client_secret, refresh_token)
    }

    pub(in crate::auth::vertex) fn build_revocation_form(
        refresh_token: &str,
    ) -> Zeroizing<Vec<u8>> {
        revocation_form(refresh_token)
    }

    pub(in crate::auth::vertex) async fn verify_with_jwks<F, Fut>(
        login: UnverifiedLogin,
        client_id: &str,
        nonce: &str,
        jwks: F,
    ) -> Result<(format::Account, format::Tokens), LlmError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<JwkSet, LlmError>>,
    {
        verify_login(login, client_id, nonce, jwks).await
    }
}
