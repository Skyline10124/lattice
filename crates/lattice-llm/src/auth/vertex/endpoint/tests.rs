// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Google Desktop OAuth 的表单字段、响应分类与 ID token 验签；通用的 JWT 与回调校验由 SIWC 测试覆盖。

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use jsonwebtoken::{EncodingKey, Header};
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use super::*;

const CLOUD_RO: &str = "https://www.googleapis.com/auth/cloud-platform.read-only";
const CLOUD_RW: &str = "https://www.googleapis.com/auth/cloud-platform";
const CLIENT_ID: &str = "vertex-client-991.apps.googleusercontent.com";

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

fn reply(status: u16, body: &Value) -> HttpReply {
    HttpReply {
        status,
        headers: HeaderMap::new(),
        body: Zeroizing::new(serde_json::to_vec(body).unwrap()),
    }
}

fn form<const N: usize>(bytes: &[u8], expected: [(&str, &str); N]) {
    let actual: BTreeMap<String, String> =
        url::form_urlencoded::parse(bytes).into_owned().collect();
    let expected: BTreeMap<String, String> = expected
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(actual, expected);
}

fn previous() -> format::Tokens {
    format::Tokens {
        access_token: Secret("ya29.old".into()),
        refresh_token: Secret("1//keep-original-refresh".into()),
        id_token: Secret("keep-original-id".into()),
        expires_at: now().to_rfc3339(),
        scopes: vec!["openid".into(), "email".into(), CLOUD_RO.into()],
    }
}

fn test_jwks() -> JwkSet {
    serde_json::from_str(include_str!("../../siwc/endpoint/test-jwks.json")).unwrap()
}

fn id_token(issuer: &str) -> String {
    let now = Utc::now().timestamp();
    let claims = json!({
        "iss": issuer,
        "aud": CLIENT_ID,
        "sub": "sub-1",
        "email": "alice@example.com",
        "nonce": "nonce-ok",
        "exp": now + 3600,
        "nbf": now - 60
    });
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("local-rsa".into());
    jsonwebtoken::encode(
        &header,
        &claims,
        &EncodingKey::from_rsa_der(include_bytes!("../../siwc/endpoint/test-key.der")),
    )
    .unwrap()
}

#[test]
fn google_forms_carry_client_secret_and_revocation_needs_only_the_token() {
    let grant = CodeGrant {
        client_id: "cid+1&=",
        client_secret: "sec+2&=",
        code: "code+3&=",
        verifier: "verifier-abc",
        redirect_uri: "http://127.0.0.1:41234/auth/callback",
    };
    form(
        &code_form(&grant),
        [
            ("grant_type", "authorization_code"),
            ("client_id", "cid+1&="),
            ("client_secret", "sec+2&="),
            ("code", "code+3&="),
            ("code_verifier", "verifier-abc"),
            ("redirect_uri", "http://127.0.0.1:41234/auth/callback"),
        ],
    );
    form(
        &refresh_form("cid+1", "sec+2", "1//rt+3"),
        [
            ("grant_type", "refresh_token"),
            ("client_id", "cid+1"),
            ("client_secret", "sec+2"),
            ("refresh_token", "1//rt+3"),
        ],
    );
    form(&revocation_form("1//rt+3"), [("token", "1//rt+3")]);
    assert!(
        confirm_revocation(200).is_ok(),
        "Google /revoke 返回 HTTP 200 即确认撤销"
    );
    assert!(confirm_revocation(400).is_err());
}

#[test]
fn refresh_response_retains_omitted_fields_and_classifies_errors() {
    let previous = previous();
    let refresh = |status: u16, body: Value| refresh_reply(&reply(status, &body), &previous, now());

    // Google 常见刷新响应省略 refresh_token 与 scope，保留原值与登录时保存的 id_token。
    let kept = refresh(
        200,
        json!({
            "access_token": "ya29.new-access",
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": "ignored-refresh-id-token"
        }),
    )
    .unwrap_or_else(|_| panic!("省略 refresh_token 与 scope 的刷新响应应合法"));
    assert_eq!(kept.access_token.0, "ya29.new-access");
    assert_eq!(kept.refresh_token.0, "1//keep-original-refresh");
    assert_eq!(kept.id_token.0, "keep-original-id");
    assert_eq!(kept.scopes, previous.scopes);

    // 带回新 refresh_token 与 scope 时轮换保存。
    let rotated = refresh(
        200,
        json!({
            "access_token": "ya29.rotated",
            "refresh_token": "1//rotated-refresh",
            "token_type": "Bearer",
            "expires_in": 1800,
            "scope": format!("openid email {CLOUD_RW}")
        }),
    )
    .unwrap_or_else(|_| panic!("带新 refresh_token 的刷新响应应合法"));
    assert_eq!(rotated.refresh_token.0, "1//rotated-refresh");
    assert_eq!(rotated.scopes, ["openid", "email", CLOUD_RW]);

    // 明确给出的 scope 缺少云权限时拒绝。
    assert!(matches!(
        refresh(
            200,
            json!({"access_token": "ya29.x", "token_type": "Bearer", "expires_in": 3600, "scope": "openid email"})
        ),
        Err(RefreshFailure::Other(_))
    ));

    assert!(matches!(
        refresh(400, json!({"error": "invalid_grant"})),
        Err(RefreshFailure::InvalidToken("invalid_grant"))
    ));
    for code in ["invalid_client", "unauthorized_client"] {
        match refresh(401, json!({"error": code})) {
            Err(RefreshFailure::Other(LlmError::ProviderHttp {
                retryable, message, ..
            })) => {
                assert!(!retryable, "{code} 必须不可重试");
                assert!(message.contains("lattice auth set vertex"), "{message}");
            }
            _ => panic!("{code} 应映射为不可重试 ProviderHttp"),
        }
    }
    for status in [500, 503, 429] {
        match refresh(status, json!({})) {
            Err(RefreshFailure::Other(LlmError::ProviderHttp { retryable, .. })) => {
                assert!(retryable, "HTTP {status} 应为可重试错误");
            }
            _ => panic!("HTTP {status} 应映射为可重试 ProviderHttp"),
        }
    }

    // 换码响应缺少 refresh_token、id_token 或云 scope 时均拒绝。
    for bad in [
        json!({"access_token":"a","id_token":"i","token_type":"Bearer","expires_in":3600,"scope":CLOUD_RO}),
        json!({"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600,"scope":CLOUD_RO}),
        json!({"access_token":"a","refresh_token":"r","id_token":"i","token_type":"Bearer","expires_in":3600,"scope":"openid email"}),
    ] {
        assert!(
            matches!(
                exchange_reply(&reply(200, &bad), now()),
                Err(ExchangeFailure::Other(_))
            ),
            "非法登录换码响应必须拒绝：{bad}"
        );
    }
    assert!(matches!(
        exchange_reply(&reply(400, &json!({"error": "invalid_grant"})), now()),
        Err(ExchangeFailure::InvalidGrant)
    ));
}

#[tokio::test]
async fn id_token_accepts_both_google_issuers_and_reloads_jwks_once() {
    for issuer in ["https://accounts.google.com", "accounts.google.com"] {
        let account = verify(&id_token(issuer), CLIENT_ID, "nonce-ok", || async {
            Ok(test_jwks())
        })
        .await
        .unwrap();
        assert_eq!(account.subject.0, "sub-1");
        assert_eq!(account.email, "alice@example.com");
    }

    // 首次 JWKS 缺少 kid 时只重新拉取一次。
    let fetches = AtomicUsize::new(0);
    verify(
        &id_token("https://accounts.google.com"),
        CLIENT_ID,
        "nonce-ok",
        || {
            let first = fetches.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                Ok(if first {
                    JwkSet { keys: Vec::new() }
                } else {
                    test_jwks()
                })
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(fetches.load(Ordering::SeqCst), 2);

    assert!(
        verify(
            &id_token("https://evil.example"),
            CLIENT_ID,
            "nonce-ok",
            || async { Ok(test_jwks()) }
        )
        .await
        .is_err(),
        "非 Google issuer 必须被拒绝"
    );
}
