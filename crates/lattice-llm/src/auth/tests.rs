// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::{Availability, ConfigurationRequirement};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
};

const KEY: &str = "credential-test-secret-7J29";

pub(super) fn fixture() -> (tempfile::TempDir, AuthStore) {
    let directory = tempfile::tempdir().unwrap();
    let store = AuthStore::new(directory.path().join("config"));
    (directory, store)
}

pub(super) fn write(store: &AuthStore, bytes: impl AsRef<[u8]>) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&store.directory)
        .unwrap();
    let path = store.directory.join("auth.json");
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn state(store: &AuthStore, provider: &str) -> Availability {
    store
        .status()
        .unwrap()
        .providers
        .into_iter()
        .find(|row| row.provider == provider)
        .unwrap()
        .availability
}

fn is_invalid(store: &AuthStore, provider: &str) -> bool {
    matches!(state(store, provider), Availability::Invalid { .. })
}

#[test]
fn login_transaction_preserves_other_keys_and_distinguishes_stale_registration() {
    let (_directory, store) = fixture();
    let expected = store.load().unwrap();
    let host = Secret("urn:uuid:842552aa-85f2-491e-ac5c-60025a71628b".into());
    let host_value = host.0.clone();
    assert!(
        store
            .replace_chatgpt(
                &expected,
                format::Credential::Chatgpt {
                    host_id: host,
                    client_id: None,
                    account: None,
                    tokens: None
                },
                || Ok(()),
                |_| {},
            )
            .is_ok()
    );
    let expected = store.load().unwrap();
    store.set("openai", "parallel-test-key").unwrap();
    assert!(
        store
            .replace_chatgpt(
                &expected,
                format::Credential::Chatgpt {
                    host_id: Secret(host_value.clone()),
                    client_id: Some(Secret("issued-client".into())),
                    account: None,
                    tokens: None
                },
                || Ok(()),
                |_| {},
            )
            .is_ok()
    );
    assert_eq!(
        store.load().unwrap().api_key("openai"),
        Some("parallel-test-key")
    );
    let before = fs::read(store.directory.join("auth.json")).unwrap();
    let mut publication_checked = false;
    let conflict = store.replace_chatgpt(
        &expected,
        format::Credential::Chatgpt {
            host_id: Secret(host_value),
            client_id: Some(Secret("stale-client".into())),
            account: None,
            tokens: None,
        },
        || {
            publication_checked = true;
            Ok(())
        },
        |_| {},
    );
    assert!(matches!(conflict, Err(UpdateError::Conflict)));
    assert!(!publication_checked);
    assert_eq!(fs::read(store.directory.join("auth.json")).unwrap(), before);
}

pub(crate) fn chatgpt() -> serde_json::Value {
    serde_json::json!({"type":"chatgpt", "host_id":"host", "client_id":"client", "account":{"subject":"subject", "email":"user@example.com"}, "tokens":{
        "access_token":"access-test-secret", "refresh_token":"refresh-test-secret", "id_token":"id-test-secret",
        "expires_at":"2020-01-01T00:00:00+00:00", "scopes":["openid", "chatgpt.tokens.use.direct"]
    }})
}

#[test]
fn credential_entries_reject_arrays() {
    let (_directory, store) = fixture();
    write(
        &store,
        r#"{"version":1,"providers":{"openai":["api_key","example"]}}"#,
    );
    assert!(is_invalid(&store, "openai"));
}

#[test]
fn credential_entries_validate_the_entire_provider_id() {
    let (_directory, store) = fixture();
    write(
        &store,
        r#"{"version":1,"providers":{"openai/extra":{"type":"api_key","key":"example"}}}"#,
    );
    assert!(is_invalid(&store, "openai"));
}

#[test]
fn provider_configuration_errors_keep_path_line_and_reason() {
    let (_directory, store) = fixture();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&store.directory)
        .unwrap();
    let path = store.directory.join("providers.toml");
    fs::write(
        &path,
        "[providers.custom]\nbase_url = 'https://example.com'\n",
    )
    .unwrap();
    let message = store.status().unwrap_err().to_string();
    assert!(message.starts_with(&path.display().to_string()));
    assert!(message.contains(":1: new provider requires protocol"));
}

#[test]
fn set_remove_and_current_registry_policy() {
    let (_directory, store) = fixture();
    assert_eq!(
        state(&store, "deepseek"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::ApiKey
        }
    );
    assert_eq!(
        state(&store, "ollama"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::Declaration
        }
    );
    assert!(!store.directory.exists());
    for provider in ["openai", "anthropic", "google"] {
        store.set(provider, KEY).unwrap();
        assert_eq!(state(&store, provider), Availability::Ready);
    }
    let path = store.directory.join("auth.json");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for provider in ["unknown", "ollama", "chatgpt"] {
        assert!(store.set(provider, KEY).is_err());
    }
    fs::write(
        store.directory.join("providers.toml"),
        "[providers.openai]\nauth = 'none'\n",
    )
    .unwrap();
    assert!(matches!(
        store.set("openai", KEY),
        Err(AuthError::UnsupportedAuth)
    ));
    assert_eq!(state(&store, "openai"), Availability::Ready);
    fs::write(
        store.directory.join("providers.toml"),
        "[providers.local]\nprotocol = 'anthropic-messages'\nbase_url = 'http://localhost:8000'\n",
    )
    .unwrap();
    store.set("local", KEY).unwrap();
    fs::write(store.directory.join("providers.toml"), "").unwrap();
    store.remove_api_key("local").unwrap();
    store.remove_api_key("anthropic").unwrap();
    store.remove_api_key("anthropic").unwrap();
    assert_eq!(
        state(&store, "anthropic"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::ApiKey
        }
    );
    assert_eq!(state(&store, "google"), Availability::Ready);
}

#[test]
fn saved_key_round_trips_and_setting_again_replaces_it() {
    let (_directory, store) = fixture();
    for expected in [KEY, "replacement-key-9F28"] {
        store.set("openai", expected).unwrap();
        let document = CredentialDirectory::open(&store.directory)
            .unwrap()
            .unwrap()
            .read()
            .unwrap();
        let Some(format::Credential::ApiKey { key }) = document.providers.get("openai") else {
            panic!("API key entry is missing");
        };
        assert!(key.0 == expected, "saved key differs from supplied key");
    }
}

#[test]
fn removing_keys_does_not_require_a_valid_provider_registry() {
    let (_directory, store) = fixture();
    store.set("openai", KEY).unwrap();
    fs::write(store.directory.join("providers.toml"), "[broken").unwrap();
    assert!(store.remove_api_key("openai").unwrap());
    assert!(!store.remove_api_key("already-missing").unwrap());
    let document = CredentialDirectory::open(&store.directory)
        .unwrap()
        .unwrap()
        .read()
        .unwrap();
    assert!(!document.providers.contains_key("openai"));
}

#[test]
fn input_errors_describe_the_key_and_available_providers() {
    let (_directory, store) = fixture();
    for key in ["", "bad\nkey", &"k".repeat(16_385)] {
        let error = store.set("openai", key).unwrap_err();
        assert_eq!(
            error.to_string(),
            "API key must be 1–16384 bytes and contain no control characters"
        );
    }
    let message = store.set("not-registered", KEY).unwrap_err().to_string();
    assert!(message.contains("not-registered"));
    assert!(message.contains("available providers for auth set:"));
    for provider in ["openai", "anthropic", "google", "deepseek"] {
        assert!(message.contains(provider));
    }
    assert!(!message.contains("ollama"));
    assert!(!message.contains("chatgpt"));
}

#[test]
fn owner_read_only_credentials_are_accepted_without_permission_changes() {
    let (_directory, store) = fixture();
    store.set("openai", KEY).unwrap();
    let path = store.directory.join("auth.json");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    assert_eq!(state(&store, "openai"), Availability::Ready);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o400
    );
}

#[test]
fn configuration_directory_permissions_are_private_and_not_repaired() {
    let (_directory, store) = fixture();
    assert!(!store.directory.exists());
    store.set("openai", KEY).unwrap();
    assert_eq!(
        fs::metadata(&store.directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let path = store.directory.join("auth.json");
    let original = fs::read(&path).unwrap();
    fs::set_permissions(&store.directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(is_invalid(&store, "openai"));
    let reason = "configuration directory permissions are too broad; group and other permissions must be absent; permissions were not changed";
    assert_eq!(
        store.status().unwrap().error.unwrap(),
        format!("auth.json: {reason}")
    );
    for error in [
        store.set("openai", "replacement").unwrap_err(),
        store.remove_api_key("openai").unwrap_err(),
    ] {
        assert!(matches!(error, AuthError::InvalidFile(message) if message == reason));
    }
    assert_eq!(
        fs::metadata(&store.directory).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(fs::read(&path).unwrap() == original);
    for mode in [0o700, 0o500, 0o700] {
        fs::set_permissions(&store.directory, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(state(&store, "openai"), Availability::Ready);
        assert_eq!(
            fs::metadata(&store.directory).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    store.set("openai", "replacement").unwrap();
    assert!(store.remove_api_key("openai").unwrap());
}

#[test]
fn invalid_files_are_never_overwritten_and_status_stays_safe() {
    let (_directory, store) = fixture();
    for source in [
        format!(r#"{{"version":2,"providers":{{"openai":{{"type":"api_key","key":"{KEY}"}}}}}}"#),
        format!(r#"{{"version":1,"providers":{{"openai":{{"type":"api_key","key":"{KEY}","unknown":true}}}}}}"#),
        format!(r#"{{"version":1,"providers":{{"openai":{{"type":"{KEY}"}}}}}}"#),
        r#"{"version":1,"providers":{"openai":{"type":"api_key","key":""}}}"#.into(),
        r#"{"version":1,"providers":{"openai":{"type":"api_key","key":"bad\u0085key"}}}"#.into(),
        r#"{"version":1,"providers":{"chatgpt":{"type":"api_key","key":"wrong"}}}"#.into(),
        r#"{"version":1,"providers":{},"unknown":true}"#.into(),
        r#"{"version":1,"version":1,"providers":{}}"#.into(),
        r#"{"version":1,"providers":{"openai":{"type":"api_key","key":"a"},"openai":{"type":"api_key","key":"b"}}}"#.into(),
        r#"[1,{}]"#.into(),
        r#"{"version":1,"providers":{}} false"#.into(),
        format!(r#"{{"version":1,"providers":{{"openai":{{"type":"api_key","key":"{}"}}}}}}"#, "k".repeat(16_385)),
    ] {
        write(&store, &source);
        let status = store.status().unwrap();
        assert!(is_invalid(&store, "openai"));
        assert_eq!(
            state(&store, "ollama"),
            Availability::Unconfigured {
                requirement: ConfigurationRequirement::Declaration
            }
        );
        assert!(status.error.is_some());
        let set = store.set("openai", "replacement").unwrap_err();
        let remove = store.remove_api_key("openai").unwrap_err();
        assert!(!format!("{status:?} {set:?} {set} {remove:?} {remove}").contains(KEY));
        assert!(fs::read(store.directory.join("auth.json")).unwrap() == source.as_bytes());
    }
}

#[test]
fn chatgpt_material_survives_api_key_updates_and_logged_out_records_are_valid() {
    let (_directory, store) = fixture();
    let entry = chatgpt();
    let source = serde_json::json!({"version":1,"providers":{"chatgpt":entry}});
    write(&store, source.to_string());
    store.set("deepseek", KEY).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(store.directory.join("auth.json")).unwrap()).unwrap();
    assert_eq!(saved["providers"]["chatgpt"], entry);
    assert!(matches!(
        store.remove_api_key("chatgpt"),
        Err(AuthError::UnsupportedAuth)
    ));
    let status = store.status().unwrap();
    let row = status
        .providers
        .iter()
        .find(|row| row.provider == "chatgpt")
        .unwrap();
    assert_eq!(row.availability, Availability::Ready);
    assert_eq!(row.email.as_deref(), Some("user@example.com"));
    assert_eq!(row.expires_at.as_deref(), Some("2020-01-01T00:00:00+00:00"));
    let document = format::parse(&fs::read(store.directory.join("auth.json")).unwrap()).unwrap();
    assert!(
        matches!(document.providers.get("deepseek"), Some(format::Credential::ApiKey { key }) if key.0 == KEY)
    );
    let debug = format!("{document:?}");
    let public = serde_json::to_string(&status).unwrap();
    for secret in [
        KEY,
        "access-test-secret",
        "refresh-test-secret",
        "id-test-secret",
    ] {
        assert!(!debug.contains(secret));
        assert!(!public.contains(secret));
    }
    store.remove_api_key("deepseek").unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(store.directory.join("auth.json")).unwrap()).unwrap();
    assert!(saved["providers"]["chatgpt"] == entry);
    for entry in [
        serde_json::json!({"type":"chatgpt","host_id":"host"}),
        serde_json::json!({"type":"chatgpt","host_id":"host","client_id":"client","account":{"subject":"subject","email":"user@example.com"}}),
    ] {
        write(
            &store,
            serde_json::json!({"version":1,"providers":{"chatgpt":entry}}).to_string(),
        );
        assert_eq!(
            state(&store, "chatgpt"),
            Availability::Unconfigured {
                requirement: ConfigurationRequirement::ChatgptLogin
            }
        );
    }
    for path in ["expires_at", "access_token"] {
        let mut entry = chatgpt();
        entry["tokens"][path] = serde_json::json!("invalid");
        if path == "access_token" {
            entry["tokens"][path] = serde_json::Value::Null;
        }
        write(
            &store,
            serde_json::json!({"version":1,"providers":{"chatgpt":entry}}).to_string(),
        );
        assert!(is_invalid(&store, "chatgpt"));
    }
}

#[test]
fn permissions_links_and_special_files_are_rejected_without_repair() {
    let (_directory, store) = fixture();
    store.set("openai", KEY).unwrap();
    let path = store.directory.join("auth.json");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(is_invalid(&store, "openai"));
    assert!(store.set("openai", "replacement").is_err());
    assert!(store.remove_api_key("openai").is_err());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o644
    );
    fs::rename(&path, store.directory.join("original")).unwrap();
    fs::set_permissions(
        store.directory.join("original"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    symlink("original", &path).unwrap();
    assert!(is_invalid(&store, "openai"));
    assert!(
        store
            .status()
            .unwrap()
            .error
            .unwrap()
            .contains("symbolic link")
    );
    assert!(store.set("openai", "replacement").is_err());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(is_invalid(&store, "openai"));
    assert!(
        store.set("openai", "replacement").is_err(),
        "auth.json 位置被目录占用时写入必须拒绝"
    );
    assert!(path.is_dir(), "被拒绝后占位的目录不得被删除或覆盖");
    fs::remove_dir(&path).unwrap();
    fs::rename(store.directory.join("original"), &path).unwrap();
    assert_eq!(state(&store, "openai"), Availability::Ready);
    let alias = store.directory.with_file_name("alias");
    symlink(&store.directory, &alias).unwrap();
    let linked = AuthStore::new(alias);
    assert!(is_invalid(&linked, "openai"));
    assert!(
        linked
            .status()
            .unwrap()
            .error
            .unwrap()
            .contains("symbolic link")
    );
    assert!(linked.set("openai", KEY).is_err());
    let plain_config = store.directory.with_file_name("plain-config");
    fs::write(&plain_config, b"not a directory").unwrap();
    let file_backed = AuthStore::new(plain_config.clone());
    assert_eq!(
        file_backed.load().err().unwrap().to_string(),
        "auth.json: configuration directory must be a directory, not a symbolic link",
        "普通文件冒充配置目录时读取诊断文案必须保持兼容"
    );
    assert_eq!(
        file_backed
            .remove_api_key("openai")
            .unwrap_err()
            .to_string(),
        "auth.json: configuration directory must be a directory, not a symbolic link",
        "普通文件冒充配置目录时删除凭据错误文案必须保持兼容"
    );
    assert_eq!(
        ensure_configuration_directory(&plain_config)
            .unwrap_err()
            .to_string(),
        "auth.json: configuration directory must be a directory, not a symbolic link",
        "普通文件冒充配置目录时目录准备错误文案必须保持兼容"
    );
}

#[test]
fn key_and_file_byte_limits_include_serialized_size() {
    let (_directory, store) = fixture();
    for key in ["", "a\n", "a\0", "a\u{7f}", "a\u{85}", &"é".repeat(8_193)] {
        assert!(store.set("openai", key).is_err());
    }
    store.set("openai", "k").unwrap();
    assert_eq!(state(&store, "openai"), Availability::Ready);
    store.set("openai", &"é".repeat(8_192)).unwrap();
    let original = fs::read(store.directory.join("auth.json")).unwrap();
    let mut document = format::Document::default();
    for index in 0..64 {
        document.providers.insert(
            format!("p{index}"),
            format::Credential::ApiKey {
                key: Secret("\\".repeat(16_384)),
            },
        );
    }
    let directory = CredentialDirectory::open(&store.directory)
        .unwrap()
        .unwrap();
    assert!(directory.write(&document).is_err());
    assert!(fs::read(store.directory.join("auth.json")).unwrap() == original);
    let mut padded = original;
    padded.resize(1_048_576, b' ');
    write(&store, &padded);
    assert_eq!(state(&store, "openai"), Availability::Ready);
    padded.push(b' ');
    write(&store, &padded);
    assert!(is_invalid(&store, "openai"));
    assert!(store.set("openai", KEY).is_err());
}

#[test]
fn successful_replacement_is_private_and_failed_temporary_creation_preserves_original() {
    let (_directory, store) = fixture();
    store.set("openai", KEY).unwrap();
    let path = store.directory.join("auth.json");
    let original = fs::read(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 1);
    fs::set_permissions(&store.directory, fs::Permissions::from_mode(0o500)).unwrap();
    let failed = store.set("openai", "replacement");
    fs::set_permissions(&store.directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(
        failed,
        Err(AuthError::Io {
            operation: "create temporary credential file",
            kind: std::io::ErrorKind::PermissionDenied
        })
    ));
    assert!(fs::read(&path).unwrap() == original);
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 1);
}

#[test]
fn private_file_errors_preserve_english_auth_error_surface() {
    let cases = [
        (
            PrivateFileError::WrongOwner,
            "auth.json: file and directory must belong to the current user",
        ),
        (
            PrivateFileError::NotADirectory,
            "auth.json: configuration directory must be a directory, not a symbolic link",
        ),
        (
            PrivateFileError::DirectorySymlink,
            "auth.json: configuration directory must be a directory, not a symbolic link",
        ),
        (
            PrivateFileError::BroadDirectoryPermissions,
            "auth.json: configuration directory permissions are too broad; group and other permissions must be absent; permissions were not changed",
        ),
        (
            PrivateFileError::DirectoryDisappeared,
            "configuration directory disappeared",
        ),
        (
            PrivateFileError::NotARegularFile,
            "auth.json: credential file must be a regular file",
        ),
        (
            PrivateFileError::FileSymlink,
            "auth.json: credential file must not be a symbolic link",
        ),
        (
            PrivateFileError::BroadFilePermissions,
            "auth.json: credential file must not grant group or other permissions; permissions were not changed",
        ),
        (
            PrivateFileError::FileTooLarge { max_bytes: 1 },
            "auth.json: file exceeds 1 MiB",
        ),
        (
            PrivateFileError::DirectorySyncAfterReplace {
                source: std::io::Error::from(std::io::ErrorKind::Other),
            },
            "auth.json: sync directory after replacement (file may already have changed) failed (Other)",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            AuthError::from(input).to_string(),
            expected,
            "PrivateFileError 转换后的英文诊断文案必须保持不变"
        );
    }
}

pub(crate) fn vertex() -> serde_json::Value {
    serde_json::json!({
        "type": "vertex",
        "client_id": "vertex-client-id-123.apps.googleusercontent.com",
        "client_secret": "GOCSPX-vertex-client-secret-456",
        "project": "demo-proj",
        "location": "global",
        "account": {
            "subject": "google-sub-789",
            "email": "dev@example.com"
        },
        "tokens": {
            "access_token": "ya29.vertex-access-secret",
            "refresh_token": "1//vertex-refresh-secret",
            "id_token": "vertex-id-token-secret",
            "expires_at": "2099-01-01T00:00:00Z",
            "scopes": ["openid", "email", "https://www.googleapis.com/auth/cloud-platform.read-only"]
        }
    })
}

#[test]
fn vertex_client_and_token_lifecycle_validation_and_redaction() {
    let (_directory, store) = fixture();
    // 无需 providers.toml，默认即提示缺少 vertex_client。
    assert_eq!(
        state(&store, "vertex"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexClient
        }
    );

    // 1. 支持多行 Google Desktop client (`installed`) JSON 录入，自动读取 project_id 并默认 location = "global"
    let installed_json = r#"{
        "installed": {
            "client_id": "cid-1.apps.googleusercontent.com",
            "project_id": "my-oauth-proj",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": "https://oauth2.googleapis.com/token",
            "client_secret": "secret-alpha-123",
            "redirect_uris": ["http://localhost"]
        }
    }"#;
    store.set("vertex", installed_json).unwrap();
    assert_eq!(
        state(&store, "vertex"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexLogin
        }
    );
    let credentials = store.load().unwrap();
    assert!(credentials.vertex_client_configured());
    assert!(!credentials.vertex_logged_in());
    assert_eq!(
        credentials.vertex_endpoint(),
        Some(("my-oauth-proj", "global", None)),
        "installed JSON 应提取 project_id 并在省略 location 时默认回退 global"
    );
    assert_eq!(
        credentials.redact("leak cid-1.apps.googleusercontent.com and secret-alpha-123"),
        "leak [REDACTED] and [REDACTED]",
        "vertex 的 client_id 与 client_secret 必须进入脱敏列表"
    );

    // 2. 写入完整登录态后，状态应反映 ready、email 与 expires_at，且全部字段参与脱敏
    write(
        &store,
        serde_json::json!({
            "version": 1,
            "providers": {
                "vertex": vertex()
            }
        })
        .to_string(),
    );
    let row = store
        .status()
        .unwrap()
        .providers
        .into_iter()
        .find(|row| row.provider == "vertex")
        .unwrap();
    assert_eq!(row.availability, Availability::Ready);
    assert_eq!(row.email.as_deref(), Some("dev@example.com"));
    assert_eq!(row.expires_at.as_deref(), Some("2099-01-01T00:00:00Z"));
    let loaded = store.load().unwrap();
    assert_eq!(
        loaded.redact(
            "id=vertex-client-id-123.apps.googleusercontent.com sec=GOCSPX-vertex-client-secret-456 sub=google-sub-789 at=ya29.vertex-access-secret rt=1//vertex-refresh-secret it=vertex-id-token-secret"
        ),
        "id=[REDACTED] sec=[REDACTED] sub=[REDACTED] at=[REDACTED] rt=[REDACTED] it=[REDACTED]"
    );

    // 3. 相同 client_id 更新 client_secret / project / location / quota_project 时保留登录态
    store
        .set(
            "vertex",
            r#"{"client_id":"vertex-client-id-123.apps.googleusercontent.com","client_secret":"GOCSPX-rotated-secret","project":"example.com:switched-proj","location":"us-central1","quota_project":"billing-proj-9"}"#,
        )
        .unwrap();
    assert_eq!(state(&store, "vertex"), Availability::Ready);
    let rotated = store.load().unwrap();
    assert_eq!(rotated.redact("GOCSPX-rotated-secret"), "[REDACTED]");
    assert_eq!(
        rotated.vertex_endpoint(),
        Some((
            "example.com:switched-proj",
            "us-central1",
            Some("billing-proj-9")
        )),
        "同 client_id 更新项目、区域与配额项目时应保留登录态并生效"
    );

    // 4. 更换 client_id 时必须清空旧登录态；空 location 自动回退 global
    store
        .set(
            "vertex",
            r#"{"client_id":"vertex-client-id-new.apps.googleusercontent.com","client_secret":"GOCSPX-new-secret","project_id":"new-proj","location":""}"#,
        )
        .unwrap();
    assert_eq!(
        state(&store, "vertex"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexLogin
        }
    );
    assert_eq!(
        store.load().unwrap().vertex_endpoint(),
        Some(("new-proj", "global", None))
    );

    // 5. 拒绝 web client JSON、缺少/非法 project 与 location、重复 project/project_id 及未知字段，且错误绝不回显敏感内容
    let sentinel = "GOCSPX-must-never-echo-9999";
    for bad in [
        format!(
            r#"{{"web":{{"client_id":"id","client_secret":"{sentinel}","project_id":"demo-proj"}}}}"#
        ),
        format!(r#"{{"client_id":"id","client_secret":"{sentinel}"}}"#),
        format!(r#"{{"installed":{{"client_id":"id","client_secret":"{sentinel}"}}}}"#),
        format!(
            r#"{{"client_id":"id","client_secret":"{sentinel}","project":"a","project_id":"b"}}"#
        ),
        format!(r#"{{"client_id":"id","client_secret":"{sentinel}","project":"BadUpper"}}"#),
        format!(
            r#"{{"client_id":"id","client_secret":"{sentinel}","project":"demo-proj","location":"us.central1"}}"#
        ),
        format!(
            r#"{{"client_id":"id","client_secret":"{sentinel}","project":"demo-proj","quota_project":"bad/quota"}}"#
        ),
        format!(
            r#"{{"client_id":"id","client_secret":"{sentinel}","project":"demo-proj","extra":1}}"#
        ),
        format!(
            r#"{{"installed":{{"client_id":"id","client_secret":"{sentinel}","project_id":"demo-proj"}},"extra":1}}"#
        ),
        format!(r#"{{"client_id":"id\n","client_secret":"{sentinel}","project":"demo-proj"}}"#),
        format!("not-json-{sentinel}"),
    ] {
        let error = store.set("vertex", &bad).unwrap_err().to_string();
        assert!(
            !error.contains(sentinel),
            "vertex client 解析失败不得回显输入原文：{error}"
        );
    }

    // 6. remove_api_key 拒绝 vertex；delete_vertex 仅在快照匹配时删除记录
    assert!(matches!(
        store.remove_api_key("vertex"),
        Err(AuthError::UnsupportedAuth)
    ));
    let snapshot = store.load().unwrap();
    assert!(store.delete_vertex(&snapshot).unwrap().0);
    let empty_snapshot = store.load().unwrap();
    assert!(!store.delete_vertex(&empty_snapshot).unwrap().0);
    assert_eq!(
        state(&store, "vertex"),
        Availability::Unconfigured {
            requirement: ConfigurationRequirement::VertexClient
        }
    );

    // 写入登录态后通过 delete_vertex 删除整条记录
    write(
        &store,
        serde_json::json!({"version": 1, "providers": {"vertex": vertex()}}).to_string(),
    );
    let logged_in_snapshot = store.load().unwrap();
    assert!(store.delete_vertex(&logged_in_snapshot).unwrap().0);
    assert!(!store.load().unwrap().vertex_client_configured());

    // 7. auth.json 严格格式校验：非法键/类型绑定、缺/非法项目与区域、半残 account/tokens 拒绝
    for bad_doc in [
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "api_key", "key": "k"}}}),
        serde_json::json!({"version": 1, "providers": {"openai": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "demo-proj", "location": "global"}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b"}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "../evil", "location": "global"}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "demo-proj", "location": "bad.loc"}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "demo-proj", "location": "global", "quota_project": "BadUpper"}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "demo-proj", "location": "global", "account": {"subject": "s", "email": "e@example.com"}}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "a", "client_secret": "b", "project": "demo-proj", "location": "global", "tokens": {"access_token": "a", "refresh_token": "r", "id_token": "i", "expires_at": "2099-01-01T00:00:00Z", "scopes": []}}}}),
        serde_json::json!({"version": 1, "providers": {"vertex": {"type": "vertex", "client_id": "", "client_secret": "b", "project": "demo-proj", "location": "global"}}}),
    ] {
        write(&store, bad_doc.to_string());
        assert!(
            is_invalid(&store, "vertex"),
            "非法 auth.json 应标为 invalid：{bad_doc}"
        );
    }
}
