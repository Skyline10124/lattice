// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Vertex 的 client 前置、登录保存、刷新失败策略、登出与移除；
//! 单飞刷新、取消、关闭排空等共享生命周期行为由 SIWC 测试覆盖。

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::endpoint::{CodeGrant, ExchangeFailure, RefreshFailure, UnverifiedLogin};
use super::oauth::challenge;
use super::*;
use crate::{Availability, ConfigurationRequirement};

const CLOUD_RO: &str = "https://www.googleapis.com/auth/cloud-platform.read-only";
const CLIENT_ID: &str = "vertex-client-991.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "GOCSPX-vertex-secret-991";

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn write_auth(dir: &std::path::Path, vertex: Value) {
    let path = dir.join("auth.json");
    fs::write(
        &path,
        json!({"version": 1, "providers": {"vertex": vertex}}).to_string(),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_client_only(dir: &std::path::Path) {
    write_auth(
        dir,
        json!({
            "type": "vertex",
            "client_id": CLIENT_ID,
            "client_secret": CLIENT_SECRET,
            "project": "demo-proj",
            "location": "global",
            "quota_project": "quota-proj-1"
        }),
    );
}

fn write_logged_in(dir: &std::path::Path, access: &str, refresh: &str, expiry: DateTime<Utc>) {
    write_auth(
        dir,
        json!({
            "type": "vertex",
            "client_id": CLIENT_ID,
            "client_secret": CLIENT_SECRET,
            "project": "demo-proj",
            "location": "global",
            "account": {"subject": "google-sub-initial", "email": "dev@example.com"},
            "tokens": {
                "access_token": access,
                "refresh_token": refresh,
                "id_token": "initial-id-token",
                "expires_at": expiry.to_rfc3339(),
                "scopes": ["openid", "email", CLOUD_RO]
            }
        }),
    );
}

fn query_params(url: &str) -> BTreeMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[derive(Default)]
struct MockState {
    refresh_calls: usize,
    revoked_tokens: Vec<String>,
    last_grant: Option<(String, String, String, String, String)>,
    exchange_outcome: Option<Result<format::Tokens, ExchangeFailure>>,
    verify_account: Option<Result<(String, String), LlmError>>,
    refresh_outcome: Option<Result<format::Tokens, RefreshFailure>>,
    revoke_failed: bool,
    exchange_entered: Option<Arc<Notify>>,
    exchange_release: Option<Arc<Notify>>,
}

struct MockEndpoint {
    state: Mutex<MockState>,
    clock: Clock,
}

impl MockEndpoint {
    fn tokens(&self, access: &str, refresh: &str) -> format::Tokens {
        format::Tokens {
            access_token: Secret(access.into()),
            refresh_token: Secret(refresh.into()),
            id_token: Secret("mock-id-token-payload".into()),
            expires_at: ((self.clock)() + TimeDelta::hours(1)).to_rfc3339(),
            scopes: vec!["openid".into(), "email".into(), CLOUD_RO.into()],
        }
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
                Some(Err(failure)) => Err(failure),
                Some(Ok(tokens)) => Ok(UnverifiedLogin { tokens }),
                None => Ok(UnverifiedLogin {
                    tokens: self.tokens("ya29.fresh-login-access", "1//fresh-login-refresh"),
                }),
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
            let (subject, email) = self
                .state
                .lock()
                .unwrap()
                .verify_account
                .take()
                .unwrap_or_else(|| Ok(("google-sub-fresh".into(), "fresh@example.com".into())))?;
            Ok((
                format::Account {
                    subject: Secret(subject),
                    email,
                },
                login.tokens,
            ))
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
        Box::pin(async move {
            let outcome = {
                let mut state = self.state.lock().unwrap();
                state.refresh_calls += 1;
                state.refresh_outcome.take()
            };
            outcome.unwrap_or_else(|| {
                Ok(self.tokens("ya29.rotated-access-token", &previous.refresh_token.0))
            })
        })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> BoxFuture<'a, Result<(), LlmError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.revoked_tokens.push(refresh_token.to_owned());
            if state.revoke_failed {
                Err(LlmError::Other("revoke failed".into()))
            } else {
                Ok(())
            }
        })
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    store: AuthStore,
    endpoint: Arc<MockEndpoint>,
    auth: VertexAuth,
    now: DateTime<Utc>,
}

impl Fixture {
    fn new() -> Self {
        let dir = private_dir();
        let store = AuthStore::new(dir.path().to_path_buf());
        let now = DateTime::from_timestamp(1_900_000_000, 0).unwrap();
        let clock: Clock = Arc::new(move || now);
        let endpoint = Arc::new(MockEndpoint {
            state: Mutex::default(),
            clock: clock.clone(),
        });
        let auth = VertexAuth::with_dependencies(store.clone(), endpoint.clone(), clock);
        Self {
            dir,
            store,
            endpoint,
            auth,
            now,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.endpoint.state.lock().unwrap()
    }

    fn auth_bytes(&self) -> Vec<u8> {
        fs::read(self.dir.path().join("auth.json")).unwrap()
    }

    /// 启动登录并以粘贴回调提交给定授权码。
    async fn login_with_code(&self, code: &str) -> OAuthLogin {
        let login = self.auth.start_login().await.unwrap();
        let params = query_params(login.authorization_url().expose());
        login
            .submit_callback(SensitiveLoginUrl::new(format!(
                "{}?state={}&code={code}",
                params["redirect_uri"], params["state"]
            )))
            .await
            .unwrap();
        login
    }
}

#[tokio::test]
async fn login_needs_client_and_saves_session_keeping_project_settings() {
    let f = Fixture::new();
    let missing = f
        .auth
        .start_login()
        .await
        .err()
        .expect("未录入 client 时启动登录必须失败");
    assert!(
        missing.to_string().contains("lattice auth set vertex"),
        "缺少 client 材料时应提示执行 lattice auth set vertex：{missing}"
    );

    write_client_only(f.dir.path());
    let login = f.auth.start_login().await.unwrap();
    let auth_url = login.authorization_url().expose().to_owned();
    let params = query_params(&auth_url);
    assert!(auth_url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"));
    assert_eq!(params["client_id"], CLIENT_ID);
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["access_type"], "offline");
    assert_eq!(params["prompt"], "consent");
    assert_eq!(params["scope"], format!("openid email {CLOUD_RO}"));
    let port = url::Url::parse(&params["redirect_uri"])
        .unwrap()
        .port()
        .expect("临时 loopback 端口必须存在");
    assert_ne!(port, 0);

    login
        .submit_callback(SensitiveLoginUrl::new(format!(
            "{}?state={}&code=paste-code-1",
            params["redirect_uri"], params["state"]
        )))
        .await
        .unwrap();
    let status = login.wait().await.unwrap();
    assert_eq!(status.provider, "vertex");
    assert_eq!(status.availability, Availability::Ready);
    assert_eq!(status.email.as_deref(), Some("fresh@example.com"));
    assert_eq!(
        f.store.load().unwrap().vertex_endpoint(),
        Some(("demo-proj", "global", Some("quota-proj-1"))),
        "登录保存必须完整保留 project、location 与 quota_project"
    );
    let grant = f.state().last_grant.clone().unwrap();
    assert_eq!(grant.0, CLIENT_ID);
    assert_eq!(grant.1, CLIENT_SECRET, "换码必须提交 client_secret");
    assert_eq!(grant.2, "paste-code-1");
    assert_eq!(params["code_challenge"], challenge(&grant.3));
    assert_eq!(grant.4, params["redirect_uri"]);
}

#[tokio::test]
async fn failed_exchange_or_verification_keeps_existing_credentials_and_redacts_secrets() {
    let f = Fixture::new();
    write_logged_in(
        f.dir.path(),
        "ya29.existing",
        "1//existing",
        f.now + TimeDelta::hours(1),
    );
    let original = f.auth_bytes();

    f.state().exchange_outcome = Some(Err(ExchangeFailure::InvalidGrant));
    let login = f.login_with_code("bad-grant-code").await;
    assert!(login.wait().await.is_err(), "invalid_grant 换码应失败");
    assert_eq!(f.auth_bytes(), original, "换码失败绝不能改写已有凭据");

    // 验签错误回显全部敏感值时，登录失败诊断必须全部脱敏。
    let leaked = [
        CLIENT_ID,
        CLIENT_SECRET,
        "paste-secret-code",
        "ya29.leaky-access",
        "1//leaky-refresh",
    ];
    let mut tokens = f.endpoint.tokens("ya29.leaky-access", "1//leaky-refresh");
    tokens.id_token = Secret("leaky-id-token".into());
    f.state().exchange_outcome = Some(Ok(tokens));
    f.state().verify_account = Some(Err(LlmError::Other(format!(
        "upstream echoed {}",
        leaked.join(" ")
    ))));
    let login = f.login_with_code("paste-secret-code").await;
    let error = login.wait().await.unwrap_err().to_string();
    for secret in leaked {
        assert!(
            !error.contains(secret),
            "登录失败诊断不得泄漏 {secret}：{error}"
        );
    }
    assert_eq!(f.auth_bytes(), original, "验签失败也不得改写已有凭据");
}

#[tokio::test]
async fn client_secret_rotated_during_login_blocks_the_commit() {
    let f = Fixture::new();
    write_client_only(f.dir.path());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    f.state().exchange_entered = Some(entered.clone());
    f.state().exchange_release = Some(release.clone());
    let login = f.login_with_code("mid-flight-client-change").await;
    entered.notified().await;
    f.store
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
    release.notify_one();
    assert!(
        login.wait().await.is_err(),
        "登录中途 client 材料变更时不得回写旧 client"
    );
    let saved: Value = serde_json::from_slice(&f.auth_bytes()).unwrap();
    assert_eq!(
        saved["providers"]["vertex"]["client_secret"],
        "GOCSPX-rotated-secret-2"
    );
}

#[tokio::test]
async fn refresh_uses_the_margin_and_failures_follow_vertex_policies() {
    let f = Fixture::new();
    let bearer =
        |token: OAuthAccessToken| token.authorization().unwrap().to_str().unwrap().to_owned();

    // 剩余有效期恰为 300 秒不刷新；少于 300 秒刷新，响应未带 refresh_token 时保留原值。
    write_logged_in(
        f.dir.path(),
        "ya29.valid-300s",
        "1//rt-1",
        f.now + TimeDelta::seconds(300),
    );
    assert_eq!(
        bearer(f.auth.access_token().await.unwrap()),
        "Bearer ya29.valid-300s"
    );
    assert_eq!(f.state().refresh_calls, 0);
    write_logged_in(
        f.dir.path(),
        "ya29.expiring-299s",
        "1//rt-keep",
        f.now + TimeDelta::seconds(299),
    );
    assert_eq!(
        bearer(f.auth.access_token().await.unwrap()),
        "Bearer ya29.rotated-access-token"
    );
    assert_eq!(f.state().refresh_calls, 1);

    // 5xx 保留凭据并可重试、诊断脱敏；invalid_client 保留材料且不可重试。
    write_logged_in(
        f.dir.path(),
        "ya29.expired",
        "1//rt-keep",
        f.now - TimeDelta::seconds(10),
    );
    f.state().refresh_outcome = Some(Err(RefreshFailure::Other(LlmError::ProviderHttp {
        status_code: 503,
        message: format!("Vertex token refresh failed: HTTP 503 leaking {CLIENT_SECRET}"),
        retryable: true,
        retry_after: None,
    })));
    let error = f.auth.access_token().await.err().unwrap();
    assert!(error.retryable(), "5xx 刷新失败必须可重试");
    assert!(
        !error.to_string().contains(CLIENT_SECRET),
        "诊断必须脱敏 client_secret"
    );
    assert!(f.store.load().unwrap().vertex_logged_in());
    f.state().refresh_outcome = Some(Err(RefreshFailure::Other(LlmError::ProviderHttp {
        status_code: 401,
        message:
            "Vertex token refresh failed: HTTP 401 invalid_client; run lattice auth set vertex"
                .into(),
        retryable: false,
        retry_after: None,
    })));
    let error = f.auth.access_token().await.err().unwrap();
    assert!(!error.retryable(), "invalid_client 必须不可重试");
    assert!(f.store.load().unwrap().vertex_logged_in());

    // invalid_grant 同时清空 account 与 tokens，保留 client，状态退回 vertex_login。
    f.state().refresh_outcome = Some(Err(RefreshFailure::InvalidToken("invalid_grant")));
    let error = f.auth.access_token().await.err().unwrap();
    assert!(
        matches!(&error, LlmError::Credential { message } if message.contains("lattice auth login vertex")),
        "invalid_grant 应提示重新登录：{error}"
    );
    assert!(!error.retryable());
    let loaded = f.store.load().unwrap();
    assert!(loaded.vertex_client_configured() && !loaded.vertex_logged_in());
    let row = f
        .store
        .status()
        .unwrap()
        .providers
        .into_iter()
        .find(|row| row.provider == "vertex")
        .unwrap();
    assert_eq!(
        row.availability,
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexLogin
        }
    );
    assert!(row.email.is_none(), "invalid_grant 必须同时清除 account");
}

#[tokio::test]
async fn logout_keeps_client_and_remove_deletes_the_record_even_when_revocation_fails() {
    let f = Fixture::new();
    write_logged_in(
        f.dir.path(),
        "ya29.logout-me",
        "1//rt-logout",
        f.now + TimeDelta::hours(1),
    );
    assert_eq!(f.auth.logout().await.unwrap(), RevocationStatus::Confirmed);
    assert_eq!(f.state().revoked_tokens, ["1//rt-logout"]);
    let loaded = f.store.load().unwrap();
    assert!(loaded.vertex_client_configured() && !loaded.vertex_logged_in());
    assert_eq!(f.auth.logout().await.unwrap(), RevocationStatus::NotNeeded);

    write_logged_in(
        f.dir.path(),
        "ya29.remove-me",
        "1//rt-remove",
        f.now + TimeDelta::hours(1),
    );
    f.state().revoke_failed = true;
    assert_eq!(
        f.auth.remove().await.unwrap(),
        RemoveVertexResult {
            removed: true,
            revocation: RevocationStatus::Unconfirmed,
        }
    );
    assert!(!f.store.load().unwrap().vertex_client_configured());
    assert_eq!(
        f.auth.remove().await.unwrap(),
        RemoveVertexResult {
            removed: false,
            revocation: RevocationStatus::NotNeeded,
        }
    );
}
