// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Vertex AI 独立 OAuth 登录、单飞刷新、登出、移除、代际保护与脱敏单元测试。

use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    os::unix::fs::PermissionsExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use jsonwebtoken::{Algorithm, EncodingKey, Header, jwk::JwkSet};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Barrier, Notify},
};

use super::endpoint::{CodeGrant, ExchangeFailure, RefreshFailure, UnverifiedLogin, test_helpers};
use super::login::parse_callback_for_test;
use super::oauth::{challenge, valid_access_token};
use super::*;
use crate::{Availability, ConfigurationRequirement, LlmError};

const CLOUD_RO: &str = "https://www.googleapis.com/auth/cloud-platform.read-only";
const CLOUD_RW: &str = "https://www.googleapis.com/auth/cloud-platform";
const CLIENT_ID: &str = "vertex-client-991.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "GOCSPX-vertex-secret-991";

fn test_jwks() -> JwkSet {
    serde_json::from_str(include_str!("../siwc/endpoint/test-jwks.json")).unwrap()
}

fn signed_id_token(claims: &Value, kid: &str) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.into());
    jsonwebtoken::encode(
        &header,
        claims,
        &EncodingKey::from_rsa_der(include_bytes!("../siwc/endpoint/test-key.der")),
    )
    .unwrap()
}

fn id_claims(issuer: &str, client_id: &str, nonce: &str, subject: &str, email: &str) -> Value {
    let now = Utc::now().timestamp();
    json!({
        "iss": issuer,
        "aud": client_id,
        "sub": subject,
        "email": email,
        "nonce": nonce,
        "exp": now + 3600,
        "nbf": now - 60
    })
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn write_auth(dir: &std::path::Path, value: Value) {
    let path = dir.join("auth.json");
    fs::write(&path, value.to_string()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_client_only(dir: &std::path::Path) {
    write_auth(
        dir,
        json!({
            "version": 1,
            "providers": {
                "vertex": {
                    "type": "vertex",
                    "client_id": CLIENT_ID,
                    "client_secret": CLIENT_SECRET,
                    "project": "demo-proj",
                    "location": "global",
                    "quota_project": "quota-proj-1"
                }
            }
        }),
    );
}

fn write_logged_in(
    dir: &std::path::Path,
    access: &str,
    refresh: &str,
    expiry: DateTime<Utc>,
    email: &str,
) {
    write_auth(
        dir,
        json!({
            "version": 1,
            "providers": {
                "vertex": {
                    "type": "vertex",
                    "client_id": CLIENT_ID,
                    "client_secret": CLIENT_SECRET,
                    "project": "demo-proj",
                    "location": "global",
                    "account": {
                        "subject": "google-sub-initial",
                        "email": email
                    },
                    "tokens": {
                        "access_token": access,
                        "refresh_token": refresh,
                        "id_token": "initial-id-token",
                        "expires_at": expiry.to_rfc3339(),
                        "scopes": ["openid", "email", CLOUD_RO]
                    }
                }
            }
        }),
    );
}

struct MockState {
    exchange_calls: usize,
    refresh_calls: usize,
    revoked_tokens: Vec<String>,
    last_grant: Option<(String, String, String, String, String)>,
    exchange_outcome: Option<Result<Value, ExchangeFailure>>,
    verify_account: Option<Result<(String, String), LlmError>>,
    refresh_outcome: Option<Result<format::Tokens, RefreshFailure>>,
    revoke_ok: bool,
    exchange_entered: Option<Arc<Notify>>,
    exchange_release: Option<Arc<Notify>>,
    refresh_entered: Option<Arc<Notify>>,
    refresh_release: Option<Arc<Notify>>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            exchange_calls: 0,
            refresh_calls: 0,
            revoked_tokens: Vec::new(),
            last_grant: None,
            exchange_outcome: None,
            verify_account: None,
            refresh_outcome: None,
            revoke_ok: true,
            exchange_entered: None,
            exchange_release: None,
            refresh_entered: None,
            refresh_release: None,
        }
    }
}

struct MockEndpoint {
    state: Mutex<MockState>,
    clock: Clock,
}

impl MockEndpoint {
    fn new(clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            clock,
        })
    }
}

impl VertexTokenEndpoint for MockEndpoint {
    fn exchange<'a>(
        &'a self,
        grant: CodeGrant<'a>,
    ) -> BoxFuture<'a, Result<UnverifiedLogin, ExchangeFailure>> {
        let captured = (
            grant.client_id.to_owned(),
            grant.client_secret.to_owned(),
            grant.code.to_owned(),
            grant.verifier.to_owned(),
            grant.redirect_uri.to_owned(),
        );
        Box::pin(async move {
            let (entered, release) = {
                let mut state = self.state.lock().unwrap();
                state.exchange_calls += 1;
                state.last_grant = Some(captured);
                (
                    state.exchange_entered.clone(),
                    state.exchange_release.clone(),
                )
            };
            if let Some(entered) = entered {
                entered.notify_one();
            }
            if let Some(release) = release {
                release.notified().await;
            }
            let outcome = self.state.lock().unwrap().exchange_outcome.take();
            match outcome {
                Some(Ok(body)) => test_helpers::parse_exchange_json(&body, (self.clock)()),
                Some(Err(err)) => Err(err),
                None => test_helpers::parse_exchange_json(
                    &json!({
                        "access_token": "ya29.fresh-login-access",
                        "refresh_token": "1//fresh-login-refresh",
                        "id_token": "mock-id-token-payload",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": format!("openid email {CLOUD_RO}")
                    }),
                    (self.clock)(),
                ),
            }
        })
    }

    fn verify<'a>(
        &'a self,
        login: UnverifiedLogin,
        _client_id: &'a str,
        _nonce: &'a str,
    ) -> BoxFuture<'a, Result<(format::Account, format::Tokens), LlmError>> {
        Box::pin(async move {
            let outcome = self.state.lock().unwrap().verify_account.take();
            match outcome {
                Some(Ok((sub, email))) => Ok((
                    format::Account {
                        subject: Secret(sub),
                        email,
                    },
                    login.tokens,
                )),
                Some(Err(err)) => Err(err),
                None => Ok((
                    format::Account {
                        subject: Secret("google-sub-fresh".into()),
                        email: "fresh@example.com".into(),
                    },
                    login.tokens,
                )),
            }
        })
    }

    fn refresh<'a>(
        &'a self,
        client_id: &'a str,
        client_secret: &'a str,
        previous: &'a format::Tokens,
    ) -> BoxFuture<'a, Result<format::Tokens, RefreshFailure>> {
        assert_eq!(client_id, CLIENT_ID, "刷新必须提交当前 client_id");
        assert_eq!(
            client_secret, CLIENT_SECRET,
            "Google Desktop OAuth 刷新必须提交 client_secret"
        );
        let prev_refresh = previous.refresh_token.0.clone();
        let prev_id = previous.id_token.0.clone();
        let prev_scopes = previous.scopes.clone();
        Box::pin(async move {
            let (entered, release) = {
                let mut state = self.state.lock().unwrap();
                state.refresh_calls += 1;
                (state.refresh_entered.clone(), state.refresh_release.clone())
            };
            if let Some(entered) = entered {
                entered.notify_one();
            }
            if let Some(release) = release {
                release.notified().await;
            }
            let outcome = self.state.lock().unwrap().refresh_outcome.take();
            match outcome {
                Some(result) => result,
                None => Ok(format::Tokens {
                    access_token: Secret("ya29.rotated-access-token".into()),
                    refresh_token: Secret(prev_refresh),
                    id_token: Secret(prev_id),
                    expires_at: ((self.clock)() + TimeDelta::hours(1)).to_rfc3339(),
                    scopes: prev_scopes,
                }),
            }
        })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> BoxFuture<'a, Result<(), LlmError>> {
        let token = refresh_token.to_owned();
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.revoked_tokens.push(token);
            if state.revoke_ok {
                Ok(())
            } else {
                Err(LlmError::Other("revoke failed".into()))
            }
        })
    }
}

fn query_params(url: &str) -> BTreeMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[test]
fn google_forms_and_revocation_confirmation_follow_desktop_oauth_rules() {
    let decode = |bytes: &[u8]| -> BTreeMap<String, String> {
        url::form_urlencoded::parse(bytes).into_owned().collect()
    };
    let grant = CodeGrant {
        client_id: "cid+1&=",
        client_secret: "sec+2&=",
        code: "code+3&=",
        verifier: "verifier-abc",
        redirect_uri: "http://127.0.0.1:41234/auth/callback",
    };
    let code = decode(&test_helpers::build_code_form(&grant));
    assert_eq!(code.len(), 6, "换码表单必须恰好包含 6 项字段");
    assert_eq!(code["grant_type"], "authorization_code");
    assert_eq!(code["client_id"], grant.client_id);
    assert_eq!(code["client_secret"], grant.client_secret);
    assert_eq!(code["code"], grant.code);
    assert_eq!(code["code_verifier"], grant.verifier);
    assert_eq!(code["redirect_uri"], grant.redirect_uri);

    let refresh = decode(&test_helpers::build_refresh_form(
        "cid+1", "sec+2", "1//rt+3",
    ));
    assert_eq!(
        refresh.len(),
        4,
        "刷新表单必须包含 client_id 与 client_secret"
    );
    assert_eq!(refresh["grant_type"], "refresh_token");
    assert_eq!(refresh["client_id"], "cid+1");
    assert_eq!(refresh["client_secret"], "sec+2");
    assert_eq!(refresh["refresh_token"], "1//rt+3");

    let revoke = decode(&test_helpers::build_revocation_form("1//rt+3"));
    assert_eq!(revoke.len(), 1, "Google 撤销表单只需提交 token");
    assert_eq!(revoke["token"], "1//rt+3");

    assert!(
        test_helpers::check_revocation(200).is_ok(),
        "Google /revoke 返回 HTTP 200 应确认撤销（即使响应体为 {{}}）"
    );
    assert!(
        test_helpers::check_revocation(400).is_err(),
        "非 200 状态码不得确认撤销"
    );
    assert!(valid_access_token("ya29.valid-token"));
    assert!(!valid_access_token("ya29.bad token"));
}

#[test]
fn refresh_response_retains_omitted_refresh_token_and_scopes_and_classifies_errors() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let previous = format::Tokens {
        access_token: Secret("ya29.old".into()),
        refresh_token: Secret("1//keep-original-refresh".into()),
        id_token: Secret("keep-original-id".into()),
        expires_at: now.to_rfc3339(),
        scopes: vec!["openid".into(), "email".into(), CLOUD_RO.into()],
    };

    // 1. Google 常见刷新响应省略 refresh_token 与 scope，应保留原值与 id_token
    let kept = test_helpers::parse_refresh_status(
        200,
        &json!({
            "access_token": "ya29.new-access",
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": "ignored-refresh-id-token"
        }),
        &previous,
        now,
    )
    .unwrap_or_else(|_| panic!("省略 refresh_token 与 scope 的刷新响应应合法"));
    assert_eq!(kept.access_token.0, "ya29.new-access");
    assert_eq!(kept.refresh_token.0, "1//keep-original-refresh");
    assert_eq!(kept.id_token.0, "keep-original-id");
    assert_eq!(kept.scopes, previous.scopes);

    // 2. 带回新 refresh_token 与 cloud-platform scope 时应轮换保存
    let rotated = test_helpers::parse_refresh_status(
        200,
        &json!({
            "access_token": "ya29.rotated",
            "refresh_token": "1//rotated-refresh",
            "token_type": "Bearer",
            "expires_in": 1800,
            "scope": format!("openid email {CLOUD_RW}")
        }),
        &previous,
        now,
    )
    .unwrap_or_else(|_| panic!("带新 refresh_token 的刷新响应应合法"));
    assert_eq!(rotated.refresh_token.0, "1//rotated-refresh");
    assert_eq!(rotated.scopes, vec!["openid", "email", CLOUD_RW]);

    // 3. 刷新响应明确给出缺少云 scope 的 scope 时必须拒绝
    assert!(
        test_helpers::parse_refresh_status(
            200,
            &json!({
                "access_token": "ya29.no-cloud",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "openid email"
            }),
            &previous,
            now,
        )
        .is_err(),
        "缺少云 API scope 的刷新响应必须被拒绝"
    );

    // 4. invalid_grant 归类为 InvalidToken
    assert!(matches!(
        test_helpers::parse_refresh_status(400, &json!({"error": "invalid_grant"}), &previous, now),
        Err(RefreshFailure::InvalidToken("invalid_grant"))
    ));

    // 5. invalid_client 与 unauthorized_client 归类为不可重试 ProviderHttp 并提示 auth set vertex
    for code in ["invalid_client", "unauthorized_client"] {
        match test_helpers::parse_refresh_status(401, &json!({"error": code}), &previous, now) {
            Err(RefreshFailure::Other(LlmError::ProviderHttp {
                retryable, message, ..
            })) => {
                assert!(!retryable, "{code} 必须不可重试");
                assert!(
                    message.contains("lattice auth set vertex"),
                    "{code} 应提示重新录入 client：{message}"
                );
            }
            _ => panic!("{code} 应映射为不可重试 ProviderHttp"),
        }
    }

    // 6. 503 与 429 归类为可重试 ProviderHttp
    for status in [500, 503, 429] {
        match test_helpers::parse_refresh_status(status, &json!({}), &previous, now) {
            Err(RefreshFailure::Other(LlmError::ProviderHttp { retryable, .. })) => {
                assert!(retryable, "HTTP {status} 应为可重试错误");
            }
            _ => panic!("HTTP {status} 应映射为可重试 ProviderHttp"),
        }
    }

    // 7. 换码响应缺少 refresh_token、id_token 或云 scope 时均拒绝
    for bad in [
        json!({"access_token":"a","id_token":"i","token_type":"Bearer","expires_in":3600,"scope":CLOUD_RO}),
        json!({"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600,"scope":CLOUD_RO}),
        json!({"access_token":"a","refresh_token":"r","id_token":"i","token_type":"Bearer","expires_in":3600,"scope":"openid email"}),
    ] {
        assert!(
            test_helpers::parse_exchange_json(&bad, now).is_err(),
            "非法登录换码响应必须拒绝：{bad}"
        );
    }
    assert!(matches!(
        test_helpers::parse_exchange_status(400, &json!({"error": "invalid_grant"}), now),
        Err(ExchangeFailure::InvalidGrant)
    ));
}

#[tokio::test]
async fn google_id_token_verification_accepts_both_issuers_reloads_jwks_once_and_rejects_tampering()
{
    let now = Utc::now();
    // 1. 支持 https://accounts.google.com 与 accounts.google.com 两个官方 issuer
    for issuer in ["https://accounts.google.com", "accounts.google.com"] {
        let token = signed_id_token(
            &id_claims(issuer, CLIENT_ID, "nonce-ok", "sub-1", "alice@example.com"),
            "local-rsa",
        );
        let login = test_helpers::parse_exchange_json(
            &json!({
                "access_token": "ya29.ok",
                "refresh_token": "1//ok",
                "id_token": token,
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": format!("openid email {CLOUD_RO}")
            }),
            now,
        )
        .unwrap_or_else(|_| panic!("合法换码响应应解析成功"));
        let (account, _) = test_helpers::verify_with_jwks(login, CLIENT_ID, "nonce-ok", || async {
            Ok(test_jwks())
        })
        .await
        .unwrap();
        assert_eq!(account.subject.0, "sub-1");
        assert_eq!(account.email, "alice@example.com");
    }

    // 2. 首次 JWKS 缺少 kid 时自动重试拉取一次
    let token = signed_id_token(
        &id_claims(
            "https://accounts.google.com",
            CLIENT_ID,
            "nonce-rot",
            "sub-rot",
            "rot@example.com",
        ),
        "local-rsa",
    );
    let login = test_helpers::parse_exchange_json(
        &json!({
            "access_token": "ya29.ok",
            "refresh_token": "1//ok",
            "id_token": token,
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": CLOUD_RO
        }),
        now,
    )
    .unwrap_or_else(|_| panic!("合法换码响应应解析成功"));
    let fetches = Arc::new(AtomicUsize::new(0));
    let fetches_ref = fetches.clone();
    let (account, _) = test_helpers::verify_with_jwks(login, CLIENT_ID, "nonce-rot", || {
        let count = fetches_ref.fetch_add(1, Ordering::SeqCst);
        async move {
            if count == 0 {
                Ok(JwkSet { keys: Vec::new() })
            } else {
                Ok(test_jwks())
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        2,
        "缺失 kid 时应仅重载一次 JWKS"
    );
    assert_eq!(account.email, "rot@example.com");

    // 3. 非法 issuer、错误 aud、错误 nonce 必须全部拒绝
    for (bad_claims, expected_nonce) in [
        (
            id_claims(
                "https://evil.example",
                CLIENT_ID,
                "nonce-ok",
                "sub",
                "a@b.com",
            ),
            "nonce-ok",
        ),
        (
            id_claims(
                "https://accounts.google.com",
                "wrong-client",
                "nonce-ok",
                "sub",
                "a@b.com",
            ),
            "nonce-ok",
        ),
        (
            id_claims(
                "https://accounts.google.com",
                CLIENT_ID,
                "nonce-ok",
                "sub",
                "a@b.com",
            ),
            "wrong-nonce",
        ),
    ] {
        let bad_token = signed_id_token(&bad_claims, "local-rsa");
        let login = test_helpers::parse_exchange_json(
            &json!({
                "access_token": "ya29.ok",
                "refresh_token": "1//ok",
                "id_token": bad_token,
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": CLOUD_RO
            }),
            now,
        )
        .unwrap_or_else(|_| panic!("结构合法的换码响应应进入验签"));
        assert!(
            test_helpers::verify_with_jwks(login, CLIENT_ID, expected_nonce, || async {
                Ok(test_jwks())
            })
            .await
            .is_err(),
            "异常声明的 Google ID token 必须被验签拒绝"
        );
    }
}

#[test]
fn callback_parser_checks_origin_state_uniqueness_and_redacts_secrets() {
    let redirect = "http://127.0.0.1:45123/auth/callback";
    let ok = SensitiveLoginUrl::new(format!("{redirect}?state=st1&code=auth-code-1#frag"));
    assert_eq!(
        parse_callback_for_test(&ok, redirect, "st1").unwrap(),
        "auth-code-1"
    );
    for bad in [
        format!("{redirect}?state=wrong&code=secret-code-1"),
        format!("{redirect}?state=st1&state=st1&code=secret-code-1"),
        format!("{redirect}?state=st1&error=access_denied&error_description=secret-desc"),
        format!("{redirect}?state=st1&code="),
        "http://localhost:45123/auth/callback?state=st1&code=secret-code-1".to_owned(),
        "http://127.0.0.1:45124/auth/callback?state=st1&code=secret-code-1".to_owned(),
    ] {
        let err = parse_callback_for_test(&SensitiveLoginUrl::new(bad), redirect, "st1")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("secret-"), "回调错误不得泄漏秘密：{err}");
    }
}

#[tokio::test]
async fn login_requires_client_supports_loopback_and_paste_and_preserves_existing_on_failure() {
    let dir = private_dir();
    let store = AuthStore::new(dir.path().to_path_buf());
    let now = Utc::now();
    let clock: Clock = Arc::new(move || now);
    let endpoint = MockEndpoint::new(clock.clone());
    let auth = VertexAuth::with_dependencies(store.clone(), endpoint.clone(), clock.clone());

    // 1. 尚未录入 client 材料时，start_login 直接以配置错误拒绝
    let missing_err = auth
        .start_login()
        .await
        .err()
        .expect("未录入 client 时启动登录必须失败");
    assert!(
        missing_err.to_string().contains("lattice auth set vertex"),
        "缺少 client 材料时应提示执行 lattice auth set vertex：{missing_err}"
    );

    // 2. 录入 client 材料后通过临时端口 loopback 回调完成首次登录
    write_client_only(dir.path());
    let login = auth.start_login().await.unwrap();
    let auth_url = login.authorization_url().expose().to_owned();
    let params = query_params(&auth_url);
    assert!(
        auth_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "授权地址必须指向官方 Google OAuth 端点"
    );
    assert_eq!(params["client_id"], CLIENT_ID);
    assert_eq!(params["response_type"], "code");
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["access_type"], "offline");
    assert_eq!(params["prompt"], "consent");
    assert_eq!(params["scope"], format!("openid email {CLOUD_RO}"));
    let redirect_url = url::Url::parse(&params["redirect_uri"]).unwrap();
    assert_eq!(redirect_url.host_str(), Some("127.0.0.1"));
    assert_eq!(redirect_url.path(), "/auth/callback");
    let port = redirect_url.port().expect("临时 loopback 端口必须非零");
    assert_ne!(port, 0);

    // 发送真实 HTTP GET 到临时 loopback 监听器
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /auth/callback?state={}&code=loopback-code-123 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
        params["state"]
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    assert!(
        String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200"),
        "合法 loopback 回调应返回 HTTP 200"
    );

    let status = login.wait().await.unwrap();
    assert_eq!(status.provider, "vertex");
    assert_eq!(status.availability, Availability::Ready);
    assert_eq!(status.email.as_deref(), Some("fresh@example.com"));
    assert_eq!(
        store.load().unwrap().vertex_endpoint(),
        Some(("demo-proj", "global", Some("quota-proj-1"))),
        "登录保存必须完整保留 project、location 与 quota_project"
    );
    let captured = endpoint.state.lock().unwrap().last_grant.clone().unwrap();
    assert_eq!(captured.0, CLIENT_ID);
    assert_eq!(captured.1, CLIENT_SECRET);
    assert_eq!(captured.2, "loopback-code-123");
    assert_eq!(params["code_challenge"], challenge(&captured.3));
    assert_eq!(captured.4, params["redirect_uri"]);

    // 3. 已有合法登录态时，再次登录如果换码失败（invalid_grant），必须保留原有有效凭据
    let before_bytes = fs::read(dir.path().join("auth.json")).unwrap();
    endpoint.state.lock().unwrap().exchange_outcome = Some(Err(ExchangeFailure::InvalidGrant));
    let retry = auth.start_login().await.unwrap();
    let retry_params = query_params(retry.authorization_url().expose());
    retry
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=bad-grant-code",
            retry_params["redirect_uri"], retry_params["state"]
        )))
        .await
        .unwrap();
    assert!(retry.wait().await.is_err(), "invalid_grant 换码应失败");
    assert_eq!(
        fs::read(dir.path().join("auth.json")).unwrap(),
        before_bytes,
        "登录换码失败绝不能破坏已有的有效凭据"
    );

    // 4. 换码或验签错误中的全部敏感值（含 client_secret、code、tokens）均须被脱敏
    let leaky_secret_err = format!(
        "upstream echoed {CLIENT_ID} {CLIENT_SECRET} paste-secret-code ya29.leaky-access 1//leaky-refresh"
    );
    endpoint.state.lock().unwrap().exchange_outcome = Some(Ok(json!({
        "access_token": "ya29.leaky-access",
        "refresh_token": "1//leaky-refresh",
        "id_token": "leaky-id-token",
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": CLOUD_RO
    })));
    endpoint.state.lock().unwrap().verify_account = Some(Err(LlmError::Other(leaky_secret_err)));
    let redact_login = auth.start_login().await.unwrap();
    let rp = query_params(redact_login.authorization_url().expose());
    redact_login
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=paste-secret-code",
            rp["redirect_uri"], rp["state"]
        )))
        .await
        .unwrap();
    let redacted_err = redact_login.wait().await.unwrap_err().to_string();
    for secret in [
        CLIENT_ID,
        CLIENT_SECRET,
        "paste-secret-code",
        "ya29.leaky-access",
        "1//leaky-refresh",
    ] {
        assert!(
            !redacted_err.contains(secret),
            "登录失败诊断不得泄漏 {secret}：{redacted_err}"
        );
    }
    assert_eq!(
        fs::read(dir.path().join("auth.json")).unwrap(),
        before_bytes,
        "验签失败也不得覆盖原有有效凭据"
    );

    // 5. 无头粘贴回调成功切换账号，覆盖 account 与 tokens 并保留 client 材料
    endpoint.state.lock().unwrap().verify_account =
        Some(Ok(("google-sub-2".into(), "second@example.com".into())));
    let switch = auth.start_login().await.unwrap();
    let sp = query_params(switch.authorization_url().expose());
    switch
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=paste-code-2",
            sp["redirect_uri"], sp["state"]
        )))
        .await
        .unwrap();
    let switched = switch.wait().await.unwrap();
    assert_eq!(switched.email.as_deref(), Some("second@example.com"));
    assert_eq!(
        store
            .status()
            .unwrap()
            .providers
            .into_iter()
            .find(|p| p.provider == "vertex")
            .unwrap()
            .email
            .as_deref(),
        Some("second@example.com")
    );
}

#[tokio::test]
async fn login_commit_point_cancel_and_concurrent_client_change_are_guarded() {
    let dir = private_dir();
    let store = AuthStore::new(dir.path().to_path_buf());
    let now = Utc::now();
    let clock: Clock = Arc::new(move || now);
    let endpoint = MockEndpoint::new(clock.clone());
    let auth = VertexAuth::with_dependencies(store.clone(), endpoint.clone(), clock.clone());

    write_logged_in(
        dir.path(),
        "ya29.existing",
        "1//existing",
        now + TimeDelta::hours(1),
        "keep@example.com",
    );
    let original = fs::read(dir.path().join("auth.json")).unwrap();

    // 1. 发布前取消必须返回 Cancelled 且不改写 auth.json
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let entered_hook = entered.clone();
    let release_hook = release.clone();
    *auth.0.before_login_write.lock().unwrap() = Some(Box::new(move || {
        entered_hook.notify_one();
        let rt = tokio::runtime::Handle::current();
        rt.block_on(release_hook.notified());
    }));
    let login = auth.start_login().await.unwrap();
    let params = query_params(login.authorization_url().expose());
    login
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=cancel-before-publish",
            params["redirect_uri"], params["state"]
        )))
        .await
        .unwrap();
    entered.notified().await;
    login.cancel();
    release.notify_one();
    assert!(
        matches!(login.wait().await, Err(LoginError::Cancelled)),
        "发布前取消应返回 LoginError::Cancelled"
    );
    assert_eq!(
        fs::read(dir.path().join("auth.json")).unwrap(),
        original,
        "发布前取消不得覆盖已有凭据"
    );

    // 2. 登录途中并发更换 client_secret 时，提交必须冲突拒绝，不覆盖新 client 材料
    let exchange_entered = Arc::new(Notify::new());
    let exchange_release = Arc::new(Notify::new());
    endpoint.state.lock().unwrap().exchange_entered = Some(exchange_entered.clone());
    endpoint.state.lock().unwrap().exchange_release = Some(exchange_release.clone());
    let login2 = auth.start_login().await.unwrap();
    let p2 = query_params(login2.authorization_url().expose());
    login2
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=mid-flight-client-change",
            p2["redirect_uri"], p2["state"]
        )))
        .await
        .unwrap();
    exchange_entered.notified().await;
    store
        .set(
            "vertex",
            &json!({
                "client_id": CLIENT_ID,
                "client_secret": "GOCSPX-rotated-secret-2",
                "project": "demo-proj",
                "location": "global"
            })
            .to_string(),
        )
        .unwrap();
    exchange_release.notify_one();
    assert!(
        login2.wait().await.is_err(),
        "登录中途 client 材料变更时不得回写旧 client"
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(dir.path().join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        saved["providers"]["vertex"]["client_secret"],
        "GOCSPX-rotated-secret-2"
    );
}

#[tokio::test]
async fn refresh_margin_single_flight_invalid_grant_logout_remove_and_shutdown() {
    let dir = private_dir();
    let store = AuthStore::new(dir.path().to_path_buf());
    let base_now = DateTime::from_timestamp(1_900_000_000, 0).unwrap();
    let clock: Clock = Arc::new(move || base_now);
    let endpoint = MockEndpoint::new(clock.clone());
    let auth = VertexAuth::with_dependencies(store.clone(), endpoint.clone(), clock.clone());

    // 1. 剩余有效期 >= 300s 时不触发刷新
    write_logged_in(
        dir.path(),
        "ya29.valid-300s",
        "1//rt-1",
        base_now + TimeDelta::seconds(300),
        "dev@example.com",
    );
    let tok = auth.access_token().await.unwrap();
    assert_eq!(
        tok.authorization().unwrap().to_str().unwrap(),
        "Bearer ya29.valid-300s"
    );
    assert_eq!(
        endpoint.state.lock().unwrap().refresh_calls,
        0,
        "剩余有效期恰好 300s 时不得发起刷新"
    );

    // 2. 剩余有效期 < 300s 时多个并发调用单飞合并为一次刷新，并保留未返回的 refresh_token
    write_logged_in(
        dir.path(),
        "ya29.expiring-299s",
        "1//rt-singleflight",
        base_now + TimeDelta::seconds(299),
        "dev@example.com",
    );
    let refresh_entered = Arc::new(Notify::new());
    let refresh_release = Arc::new(Notify::new());
    endpoint.state.lock().unwrap().refresh_entered = Some(refresh_entered.clone());
    endpoint.state.lock().unwrap().refresh_release = Some(refresh_release.clone());
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let a = auth.clone();
        let b = barrier.clone();
        handles.push(tokio::spawn(async move {
            b.wait().await;
            a.access_token().await
        }));
    }
    refresh_entered.notified().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    refresh_release.notify_one();
    for handle in handles {
        let token = handle.await.unwrap().unwrap();
        assert_eq!(
            token.authorization().unwrap().to_str().unwrap(),
            "Bearer ya29.rotated-access-token"
        );
    }
    assert_eq!(
        endpoint.state.lock().unwrap().refresh_calls,
        1,
        "并发刷新必须单飞合并为 1 次远端请求"
    );
    endpoint.state.lock().unwrap().refresh_entered = None;
    endpoint.state.lock().unwrap().refresh_release = None;

    // 3. 5xx 失败保留凭据且返回可重试错误；invalid_client 保留凭据且不可重试
    write_logged_in(
        dir.path(),
        "ya29.expired-for-5xx",
        "1//rt-keep",
        base_now - TimeDelta::seconds(10),
        "dev@example.com",
    );
    endpoint.state.lock().unwrap().refresh_outcome =
        Some(Err(RefreshFailure::Other(LlmError::ProviderHttp {
            status_code: 503,
            message: format!("Vertex token refresh failed: HTTP 503 leaking {CLIENT_SECRET}"),
            retryable: true,
            retry_after: None,
        })));
    let err_5xx = auth.access_token().await.err().unwrap();
    assert!(err_5xx.retryable(), "5xx 刷新失败必须可重试");
    assert!(
        !err_5xx.to_string().contains(CLIENT_SECRET),
        "5xx 诊断必须脱敏 client_secret"
    );
    assert!(
        store.load().unwrap().vertex_logged_in(),
        "5xx 刷新失败必须保留已有凭据"
    );

    endpoint.state.lock().unwrap().refresh_outcome =
        Some(Err(RefreshFailure::Other(LlmError::ProviderHttp {
            status_code: 401,
            message:
                "Vertex token refresh failed: HTTP 401 invalid_client; run lattice auth set vertex"
                    .into(),
            retryable: false,
            retry_after: None,
        })));
    let err_client = auth.access_token().await.err().unwrap();
    assert!(!err_client.retryable(), "invalid_client 必须不可重试");
    assert!(
        store.load().unwrap().vertex_logged_in(),
        "invalid_client 必须保留已有材料"
    );

    // 4. invalid_grant 必须同时清空 account 与 tokens（保留 client 材料），文件保持合法且状态退回 vertex_login
    endpoint.state.lock().unwrap().refresh_outcome =
        Some(Err(RefreshFailure::InvalidToken("invalid_grant")));
    let err_grant = auth.access_token().await.err().unwrap();
    assert!(
        matches!(err_grant, LlmError::Credential { ref message } if message.contains("lattice auth login vertex")),
        "invalid_grant 应返回不可重试 Credential 错误并提示重新登录：{err_grant}"
    );
    assert!(!err_grant.retryable());
    let loaded = store.load().unwrap();
    assert!(
        loaded.vertex_client_configured(),
        "invalid_grant 必须保留 client 材料"
    );
    assert!(!loaded.vertex_logged_in(), "invalid_grant 必须清除登录态");
    let row = store
        .status()
        .unwrap()
        .providers
        .into_iter()
        .find(|p| p.provider == "vertex")
        .unwrap();
    assert_eq!(
        row.availability,
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexLogin
        }
    );
    assert!(
        row.email.is_none(),
        "invalid_grant 必须同时清除 account.email"
    );

    // 5. logout 在有在途刷新时先等待其完成再撤销最新 refresh_token，并保留 client 材料
    write_logged_in(
        dir.path(),
        "ya29.expiring-for-logout",
        "1//rt-old",
        base_now - TimeDelta::seconds(5),
        "dev@example.com",
    );
    let r_entered = Arc::new(Notify::new());
    let r_release = Arc::new(Notify::new());
    endpoint.state.lock().unwrap().refresh_entered = Some(r_entered.clone());
    endpoint.state.lock().unwrap().refresh_release = Some(r_release.clone());
    endpoint.state.lock().unwrap().refresh_outcome = Some(Ok(format::Tokens {
        access_token: Secret("ya29.just-rotated".into()),
        refresh_token: Secret("1//rt-brand-new".into()),
        id_token: Secret("initial-id-token".into()),
        expires_at: (base_now + TimeDelta::hours(1)).to_rfc3339(),
        scopes: vec!["openid".into(), "email".into(), CLOUD_RO.into()],
    }));
    let refresh_task = tokio::spawn({
        let a = auth.clone();
        async move { a.access_token().await }
    });
    r_entered.notified().await;
    let logout_task = tokio::spawn({
        let a = auth.clone();
        async move { a.logout().await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    r_release.notify_one();
    assert_eq!(
        logout_task.await.unwrap().unwrap(),
        RevocationStatus::Confirmed
    );
    assert!(
        refresh_task.await.unwrap().is_err(),
        "登出代次递增后，旧刷新结果不得交付给调用方"
    );
    assert_eq!(
        endpoint
            .state
            .lock()
            .unwrap()
            .revoked_tokens
            .last()
            .map(String::as_str),
        Some("1//rt-brand-new"),
        "logout 必须撤销轮换后的最新 refresh_token"
    );
    assert!(store.load().unwrap().vertex_client_configured());
    assert!(!store.load().unwrap().vertex_logged_in());

    // 再次 logout 无 token 时返回 NotNeeded
    assert_eq!(auth.logout().await.unwrap(), RevocationStatus::NotNeeded);

    // 6. remove 在撤销失败时仍删除整条 vertex 记录并报告 Unconfirmed；再次 remove 报告 removed=false
    write_logged_in(
        dir.path(),
        "ya29.remove-me",
        "1//rt-remove",
        base_now + TimeDelta::hours(1),
        "dev@example.com",
    );
    endpoint.state.lock().unwrap().revoke_ok = false;
    endpoint.state.lock().unwrap().refresh_entered = None;
    endpoint.state.lock().unwrap().refresh_release = None;
    assert_eq!(
        auth.remove().await.unwrap(),
        RemoveVertexResult {
            removed: true,
            revocation: RevocationStatus::Unconfirmed,
        }
    );
    assert!(!store.load().unwrap().vertex_client_configured());
    assert_eq!(
        auth.remove().await.unwrap(),
        RemoveVertexResult {
            removed: false,
            revocation: RevocationStatus::NotNeeded,
        }
    );

    // 7. stop_logins 仅阻止登录，shutdown 后拒绝一切操作
    write_logged_in(
        dir.path(),
        "ya29.stop-check",
        "1//rt-stop",
        base_now + TimeDelta::hours(1),
        "dev@example.com",
    );
    auth.stop_logins();
    assert!(auth.start_login().await.is_err());
    assert!(
        auth.access_token().await.is_ok(),
        "stop_logins 后已接管 Turn 仍可取 token"
    );
    auth.shutdown().await.unwrap();
    assert!(auth.access_token().await.is_err());
    assert!(auth.logout().await.is_err());
    assert!(auth.remove().await.is_err());
}
