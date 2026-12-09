// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 后台凭据库：按当前注册表校验操作，严格读取并原子替换 auth.json。

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    sync::Mutex,
};

use lattice_store::{PrivateDirectory, PrivateFileError, PrivateFileOperation};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::provider::{Auth, config::ProviderRegistry};

mod format;
mod oauth;
mod siwc;
mod vertex;

pub use oauth::{LoginError, RevocationStatus, SensitiveLoginUrl};
pub use siwc::{ChatgptAuth, ChatgptLogin, RemoveChatgptResult};
pub use vertex::{RemoveVertexResult, VertexAuth, VertexLogin};

/// 元数据缓存与凭据共用配置目录的创建和安全检查，不读取凭据文件。
pub(crate) fn ensure_configuration_directory(path: &Path) -> Result<(), AuthError> {
    CredentialDirectory::open_or_create(path).map(|_| ())
}

const AUTH_FILE_NAME: &str = "auth.json";
const MAX_KEY_BYTES: usize = 16_384;
const MAX_FILE_BYTES: usize = 1_048_576;
// 锁覆盖读取、修改和发布；多个库句柄也不能覆盖彼此的更新。
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("auth.json: {0}")]
    InvalidFile(&'static str),
    #[error("API key must be 1–16384 bytes and contain no control characters")]
    InvalidKey,
    #[error("vertex OAuth client: {0}")]
    InvalidVertexClient(&'static str),
    #[error("{0}")]
    Internal(&'static str),
    #[error("auth.json: {operation} failed ({kind:?})")]
    Io {
        operation: &'static str,
        kind: std::io::ErrorKind,
    },
    #[error("{path}:{line}: {reason}", path = .path.display())]
    Providers {
        path: PathBuf,
        line: usize,
        reason: String,
    },
    #[error(
        "provider {provider:?} is not registered; available providers for auth set: {available}"
    )]
    UnknownProvider { provider: String, available: String },
    #[error(
        "provider does not accept credentials via auth set; auth must be bearer, x-api-key, x-goog-api-key or oauth:vertex"
    )]
    UnsupportedAuth,
}

impl AuthError {
    fn io(operation: &'static str, error: impl Into<std::io::Error>) -> Self {
        Self::Io {
            operation,
            kind: error.into().kind(),
        }
    }
}

impl From<PrivateFileError> for AuthError {
    fn from(error: PrivateFileError) -> Self {
        match error {
            PrivateFileError::InvalidName => Self::Internal("invalid credential file name"),
            PrivateFileError::WrongOwner => {
                Self::InvalidFile("file and directory must belong to the current user")
            }
            PrivateFileError::NotADirectory | PrivateFileError::DirectorySymlink => {
                Self::InvalidFile(
                    "configuration directory must be a directory, not a symbolic link",
                )
            }
            PrivateFileError::BroadDirectoryPermissions => Self::InvalidFile(
                "configuration directory permissions are too broad; group and other permissions must be absent; permissions were not changed",
            ),
            PrivateFileError::DirectoryDisappeared => {
                Self::Internal("configuration directory disappeared")
            }
            PrivateFileError::NotARegularFile => {
                Self::InvalidFile("credential file must be a regular file")
            }
            PrivateFileError::FileSymlink => {
                Self::InvalidFile("credential file must not be a symbolic link")
            }
            PrivateFileError::BroadFilePermissions => Self::InvalidFile(
                "credential file must not grant group or other permissions; permissions were not changed",
            ),
            PrivateFileError::FileTooLarge { .. } => Self::InvalidFile("file exceeds 1 MiB"),
            PrivateFileError::DirectorySyncAfterReplace { source } => Self::io(
                "sync directory after replacement (file may already have changed)",
                source,
            ),
            PrivateFileError::Io { operation, source } => {
                let operation = match operation {
                    PrivateFileOperation::CreateDirectory => "create configuration directory",
                    PrivateFileOperation::OpenDirectory | PrivateFileOperation::OpenFile => {
                        "open credential file or directory"
                    }
                    PrivateFileOperation::InspectDirectory | PrivateFileOperation::InspectFile => {
                        "inspect credential file or directory"
                    }
                    PrivateFileOperation::ReadFile => "read credential file",
                    PrivateFileOperation::CreateTemporaryFile => "create temporary credential file",
                    PrivateFileOperation::InspectTemporaryFile => {
                        "inspect temporary credential file"
                    }
                    PrivateFileOperation::WriteTemporaryFile => "write temporary credential file",
                    PrivateFileOperation::SyncTemporaryFile => "sync temporary credential file",
                    PrivateFileOperation::ReplaceFile => "replace credential file",
                };
                Self::io(operation, source)
            }
        }
    }
}

struct CredentialDirectory(PrivateDirectory);

impl CredentialDirectory {
    fn open(path: &Path) -> Result<Option<Self>, AuthError> {
        PrivateDirectory::open(path)
            .map(|dir| dir.map(Self))
            .map_err(AuthError::from)
    }

    fn open_or_create(path: &Path) -> Result<Self, AuthError> {
        PrivateDirectory::open_or_create(path)
            .map(Self)
            .map_err(AuthError::from)
    }

    fn read(&self) -> Result<format::Document, AuthError> {
        match self
            .0
            .read(OsStr::new(AUTH_FILE_NAME), Some(MAX_FILE_BYTES))?
        {
            Some(bytes) => format::parse(&bytes),
            None => Ok(format::Document::default()),
        }
    }

    fn write(&self, document: &format::Document) -> Result<(), AuthError> {
        let bytes = encode_document(document)?;
        self.0
            .replace(OsStr::new(AUTH_FILE_NAME), &bytes)
            .map_err(AuthError::from)
    }

    fn write_guarded<G>(
        &self,
        document: &format::Document,
        before_publish: impl FnOnce() -> Result<G, UpdateError>,
        published: impl FnOnce(&mut G),
    ) -> Result<(), UpdateError> {
        let bytes = encode_document(document)?;
        self.0.replace_guarded(
            OsStr::new(AUTH_FILE_NAME),
            &bytes,
            before_publish,
            published,
        )
    }
}

fn encode_document(document: &format::Document) -> Result<Zeroizing<Vec<u8>>, AuthError> {
    let mut bytes = Zeroizing::new(Vec::new());
    serde_json::to_writer(&mut *bytes, document)
        .map_err(|_| AuthError::Internal("cannot encode credentials"))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(AuthError::InvalidFile("file exceeds 1 MiB"));
    }
    Ok(bytes)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderAuthStatus {
    pub provider: String,
    pub availability: crate::Availability,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthStatus {
    pub providers_path: PathBuf,
    pub providers: Vec<ProviderAuthStatus>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

/// 凭据值仅用于内部序列化；Debug 不展示内容，释放时清零。
#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop, PartialEq, Eq)]
#[serde(transparent)]
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn validate_key(key: &str) -> Result<(), AuthError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(AuthError::InvalidKey);
    }
    Ok(())
}

struct ParsedVertexClient {
    client_id: String,
    client_secret: String,
    project: String,
    location: String,
    quota_project: Option<String>,
}

fn take_vertex_project(
    map: &mut serde_json::Map<String, serde_json::Value>,
    missing_message: &'static str,
) -> Result<String, AuthError> {
    let project = map.remove("project");
    let project_id = map.remove("project_id");
    match (project, project_id) {
        (Some(_), Some(_)) => Err(AuthError::InvalidVertexClient(
            "specify either project or project_id, not both",
        )),
        (Some(serde_json::Value::String(value)), None)
        | (None, Some(serde_json::Value::String(value))) => Ok(value),
        _ => Err(AuthError::InvalidVertexClient(missing_message)),
    }
}

fn take_vertex_location(
    map: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<String, AuthError> {
    match map.remove("location") {
        None | Some(serde_json::Value::Null) => {
            Ok(crate::provider::DEFAULT_VERTEX_LOCATION.to_owned())
        }
        Some(serde_json::Value::String(value)) if value.is_empty() => {
            Ok(crate::provider::DEFAULT_VERTEX_LOCATION.to_owned())
        }
        Some(serde_json::Value::String(value)) => Ok(value),
        Some(_) => Err(AuthError::InvalidVertexClient(
            "location must be a string when provided",
        )),
    }
}

fn take_vertex_quota_project(
    map: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>, AuthError> {
    match map.remove("quota_project") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(AuthError::InvalidVertexClient(
            "quota_project must be a string when provided",
        )),
    }
}

/// 解析 Vertex Desktop OAuth client 与项目配置 JSON；失败消息保持静态文案，绝不回显原始输入。
fn parse_vertex_client_input(raw: &str) -> Result<ParsedVertexClient, AuthError> {
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let value: serde_json::Value = serde::Deserialize::deserialize(&mut deserializer)
        .map_err(|_| AuthError::InvalidVertexClient("input must be valid JSON"))?;
    deserializer
        .end()
        .map_err(|_| AuthError::InvalidVertexClient("input must be a single JSON object"))?;
    let serde_json::Value::Object(mut map) = value else {
        return Err(AuthError::InvalidVertexClient(
            "input must be a JSON object",
        ));
    };
    if map.contains_key("web") {
        return Err(AuthError::InvalidVertexClient(
            "expected a Desktop app (installed) OAuth client JSON, not a web application client",
        ));
    }
    let parsed = if let Some(installed) = map.remove("installed") {
        if !map.is_empty() {
            return Err(AuthError::InvalidVertexClient(
                "unexpected fields alongside installed OAuth client object",
            ));
        }
        let serde_json::Value::Object(mut installed) = installed else {
            return Err(AuthError::InvalidVertexClient(
                "installed field must be a JSON object",
            ));
        };
        let Some(serde_json::Value::String(client_id)) = installed.remove("client_id") else {
            return Err(AuthError::InvalidVertexClient(
                "installed OAuth client JSON must contain string client_id and client_secret",
            ));
        };
        let Some(serde_json::Value::String(client_secret)) = installed.remove("client_secret")
        else {
            return Err(AuthError::InvalidVertexClient(
                "installed OAuth client JSON must contain string client_id and client_secret",
            ));
        };
        let project = take_vertex_project(
            &mut installed,
            "installed OAuth client JSON must contain string project_id",
        )?;
        let location = take_vertex_location(&mut installed)?;
        let quota_project = take_vertex_quota_project(&mut installed)?;
        ParsedVertexClient {
            client_id,
            client_secret,
            project,
            location,
            quota_project,
        }
    } else {
        let Some(serde_json::Value::String(client_id)) = map.remove("client_id") else {
            return Err(AuthError::InvalidVertexClient(
                "expected Desktop app (installed) OAuth client JSON or {\"client_id\": ..., \"client_secret\": ..., \"project\": ...}",
            ));
        };
        let Some(serde_json::Value::String(client_secret)) = map.remove("client_secret") else {
            return Err(AuthError::InvalidVertexClient(
                "expected Desktop app (installed) OAuth client JSON or {\"client_id\": ..., \"client_secret\": ..., \"project\": ...}",
            ));
        };
        let project = take_vertex_project(
            &mut map,
            "OAuth client JSON must contain string project (or project_id)",
        )?;
        let location = take_vertex_location(&mut map)?;
        let quota_project = take_vertex_quota_project(&mut map)?;
        if !map.is_empty() {
            return Err(AuthError::InvalidVertexClient(
                "unexpected fields in OAuth client object",
            ));
        }
        ParsedVertexClient {
            client_id,
            client_secret,
            project,
            location,
            quota_project,
        }
    };
    if validate_key(&parsed.client_id).is_err() || validate_key(&parsed.client_secret).is_err() {
        return Err(AuthError::InvalidVertexClient(
            "client_id and client_secret must be 1–16384 bytes and contain no control characters",
        ));
    }
    if crate::provider::validate_gcp_project_id(&parsed.project).is_err() {
        return Err(AuthError::InvalidVertexClient(
            "invalid Google Cloud project ID",
        ));
    }
    if crate::provider::validate_vertex_location(&parsed.location).is_err() {
        return Err(AuthError::InvalidVertexClient("invalid Vertex AI location"));
    }
    if parsed
        .quota_project
        .as_deref()
        .is_some_and(|qp| crate::provider::validate_gcp_project_id(qp).is_err())
    {
        return Err(AuthError::InvalidVertexClient(
            "invalid Google Cloud quota_project ID",
        ));
    }
    let synthesized = crate::provider::vertex_base_url(&parsed.project, &parsed.location);
    if net_guard::validate_base_url_static(&synthesized).is_err() {
        return Err(AuthError::InvalidVertexClient(
            "invalid Vertex AI endpoint synthesized from project and location",
        ));
    }
    Ok(parsed)
}

/// 只持配置目录；每次操作按需读取当前文件，不缓存秘密。
#[derive(Debug, Clone)]
pub struct AuthStore {
    directory: PathBuf,
}

#[derive(Debug)]
enum UpdateError {
    Conflict,
    Storage(AuthError),
}

impl From<AuthError> for UpdateError {
    fn from(error: AuthError) -> Self {
        Self::Storage(error)
    }
}

impl From<PrivateFileError> for UpdateError {
    fn from(error: PrivateFileError) -> Self {
        Self::Storage(AuthError::from(error))
    }
}

impl AuthStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub(crate) fn load(&self) -> Result<Credentials, AuthError> {
        let document = CredentialDirectory::open(&self.directory)?.map_or_else(
            || Ok(format::Document::default()),
            |directory| directory.read(),
        )?;
        Ok(Credentials(document))
    }

    /// 重读整份文档，仅在 ChatGPT 项仍匹配时修改，保留并发写入的其他凭据。
    fn update_chatgpt(
        &self,
        expected: &Credentials,
        update: impl FnOnce(&mut format::Credential) -> bool,
    ) -> Result<Credentials, UpdateError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let directory = CredentialDirectory::open(&self.directory)?;
        let mut document = directory.as_ref().map_or_else(
            || Ok(format::Document::default()),
            CredentialDirectory::read,
        )?;
        if document.providers.get("chatgpt") != expected.0.providers.get("chatgpt") {
            return Err(UpdateError::Conflict);
        }
        if let Some(entry) = document.providers.get_mut("chatgpt")
            && update(entry)
        {
            directory
                .ok_or(AuthError::Internal("configuration directory disappeared"))?
                .write(&document)?;
        }
        Ok(Credentials(document))
    }

    /// 首次插入或替换 ChatGPT 项，发布前由生命周期所有者再次核对取消与代次。
    fn replace_chatgpt<G>(
        &self,
        expected: &Credentials,
        replacement: format::Credential,
        before_publish: impl FnOnce() -> Result<G, UpdateError>,
        published: impl FnOnce(&mut G),
    ) -> Result<Credentials, UpdateError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let directory = CredentialDirectory::open_or_create(&self.directory)?;
        let mut document = directory.read()?;
        if document.providers.get("chatgpt") != expected.0.providers.get("chatgpt") {
            return Err(UpdateError::Conflict);
        }
        document.providers.insert("chatgpt".into(), replacement);
        directory.write_guarded(&document, before_publish, published)?;
        Ok(Credentials(document))
    }

    /// 重读整份文档，仅在 Vertex 项仍匹配时修改，保留并发写入的其他凭据。
    fn update_vertex(
        &self,
        expected: &Credentials,
        update: impl FnOnce(&mut format::Credential) -> bool,
    ) -> Result<Credentials, UpdateError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let directory = CredentialDirectory::open(&self.directory)?;
        let mut document = directory.as_ref().map_or_else(
            || Ok(format::Document::default()),
            CredentialDirectory::read,
        )?;
        if document.providers.get("vertex") != expected.0.providers.get("vertex") {
            return Err(UpdateError::Conflict);
        }
        if let Some(entry) = document.providers.get_mut("vertex")
            && update(entry)
        {
            directory
                .ok_or(AuthError::Internal("configuration directory disappeared"))?
                .write(&document)?;
        }
        Ok(Credentials(document))
    }

    /// 替换 Vertex 项，发布前由生命周期所有者再次核对取消与代次。
    fn replace_vertex<G>(
        &self,
        expected: &Credentials,
        replacement: format::Credential,
        before_publish: impl FnOnce() -> Result<G, UpdateError>,
        published: impl FnOnce(&mut G),
    ) -> Result<Credentials, UpdateError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let directory = CredentialDirectory::open_or_create(&self.directory)?;
        let mut document = directory.read()?;
        if document.providers.get("vertex") != expected.0.providers.get("vertex") {
            return Err(UpdateError::Conflict);
        }
        document.providers.insert("vertex".into(), replacement);
        directory.write_guarded(&document, before_publish, published)?;
        Ok(Credentials(document))
    }

    /// 重读整份文档，仅在 Vertex 项仍匹配时整条删除（含 client 材料与 token）。
    fn delete_vertex(&self, expected: &Credentials) -> Result<(bool, Credentials), UpdateError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let directory = CredentialDirectory::open(&self.directory)?;
        let mut document = directory.as_ref().map_or_else(
            || Ok(format::Document::default()),
            CredentialDirectory::read,
        )?;
        if document.providers.get("vertex") != expected.0.providers.get("vertex") {
            return Err(UpdateError::Conflict);
        }
        let removed = document.providers.remove("vertex").is_some();
        if removed {
            directory
                .ok_or(AuthError::Internal("configuration directory disappeared"))?
                .write(&document)?;
        }
        Ok((removed, Credentials(document)))
    }

    /// 临时借用当前凭据值供后台处理，回调结束即释放快照，不复制凭据内容。
    pub fn with_credential_values<T>(
        &self,
        operation: impl FnOnce(&[&str]) -> T,
    ) -> Result<T, AuthError> {
        let credentials = self.load()?;
        Ok(operation(&credentials.0.values()))
    }

    fn registry(&self) -> Result<ProviderRegistry, AuthError> {
        ProviderRegistry::load(self.directory.join("providers.toml")).map_err(|error| {
            AuthError::Providers {
                path: error.path,
                line: error.line,
                reason: error.reason,
            }
        })
    }

    pub fn set(&self, provider: &str, key: &str) -> Result<(), AuthError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        let registry = self.registry()?;
        let provider = registry
            .get(provider)
            .ok_or_else(|| AuthError::UnknownProvider {
                provider: provider.into(),
                available: registry
                    .iter()
                    .filter(|provider| {
                        matches!(
                            provider.auth,
                            Auth::Bearer | Auth::XApiKey | Auth::XGoogApiKey | Auth::OauthVertex
                        )
                    })
                    .map(|provider| provider.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            })?;
        match provider.auth {
            Auth::Bearer | Auth::XApiKey | Auth::XGoogApiKey => {
                validate_key(key)?;
                let directory = CredentialDirectory::open_or_create(&self.directory)?;
                let mut document = directory.read()?;
                document.providers.insert(
                    provider.id.as_str().to_owned(),
                    format::Credential::ApiKey {
                        key: Secret(key.to_owned()),
                    },
                );
                directory.write(&document)
            }
            Auth::OauthVertex => {
                let parsed = parse_vertex_client_input(key)?;
                let directory = CredentialDirectory::open_or_create(&self.directory)?;
                let mut document = directory.read()?;
                // 仅当 client_id 不变时保留既有账号与 token，更换 project/location 无需重新登录；更换 client_id 时清空旧登录态。
                let (account, tokens) = match document.providers.remove("vertex") {
                    Some(format::Credential::Vertex {
                        client_id: existing_id,
                        account,
                        tokens,
                        ..
                    }) if existing_id.0 == parsed.client_id => (account, tokens),
                    _ => (None, None),
                };
                document.providers.insert(
                    "vertex".to_owned(),
                    format::Credential::Vertex {
                        client_id: Secret(parsed.client_id),
                        client_secret: Secret(parsed.client_secret),
                        project: parsed.project,
                        location: parsed.location,
                        quota_project: parsed.quota_project,
                        account,
                        tokens,
                    },
                );
                directory.write(&document)
            }
            Auth::None | Auth::OauthChatgpt => Err(AuthError::UnsupportedAuth),
        }
    }

    pub fn remove_api_key(&self, provider: &str) -> Result<bool, AuthError> {
        let _writer = WRITER
            .lock()
            .map_err(|_| AuthError::Internal("credential writer lock is unavailable"))?;
        // 删除不要求仍在注册表中，便于清理已从 providers.toml 移除的 API key。
        let directory = CredentialDirectory::open(&self.directory)?;
        let mut document = match directory.as_ref() {
            Some(directory) => directory.read()?,
            None => format::Document::default(),
        };
        if provider == "chatgpt"
            || provider == "vertex"
            || matches!(
                document.providers.get(provider),
                Some(format::Credential::Chatgpt { .. } | format::Credential::Vertex { .. })
            )
        {
            return Err(AuthError::UnsupportedAuth);
        }
        let removed = document.providers.remove(provider).is_some();
        if removed {
            directory
                .expect("已有凭据条目时目录必然存在")
                .write(&document)?;
        }
        Ok(removed)
    }

    pub fn status(&self) -> Result<AuthStatus, AuthError> {
        let providers_path = self.directory.join("providers.toml");
        let registry = self.registry()?;
        let credentials = self.load();
        let error = credentials.as_ref().err().map(ToString::to_string);
        let providers = registry
            .iter()
            .map(|provider| provider_status(provider, credentials.as_ref()))
            .collect();
        Ok(AuthStatus {
            providers_path,
            providers,
            error,
        })
    }
}

pub(crate) fn provider_status(
    provider: &crate::provider::Provider,
    credentials: Result<&Credentials, &AuthError>,
) -> ProviderAuthStatus {
    let mut email = None;
    let mut expires_at = None;
    if let Ok(credentials) = credentials {
        match (
            provider.auth,
            credentials.0.providers.get(provider.id.as_str()),
        ) {
            (
                Auth::OauthChatgpt,
                Some(format::Credential::Chatgpt {
                    account, tokens, ..
                }),
            )
            | (
                Auth::OauthVertex,
                Some(format::Credential::Vertex {
                    account, tokens, ..
                }),
            ) => {
                email = account.as_ref().map(|account| account.email.clone());
                expires_at = tokens.as_ref().map(|tokens| tokens.expires_at.clone());
            }
            _ => {}
        }
    }
    ProviderAuthStatus {
        provider: provider.id.as_str().to_owned(),
        availability: crate::availability::provider_availability(provider, credentials),
        email,
        expires_at,
    }
}

/// 一次请求使用的凭据快照；已知值只供内部认证与诊断脱敏。
#[derive(Default)]
pub(crate) struct Credentials(format::Document);

impl Credentials {
    pub(crate) fn chatgpt_logged_in(&self) -> bool {
        matches!(
            self.0.providers.get("chatgpt"),
            Some(format::Credential::Chatgpt {
                tokens: Some(_),
                ..
            })
        )
    }

    pub(crate) fn vertex_client_configured(&self) -> bool {
        matches!(
            self.0.providers.get("vertex"),
            Some(format::Credential::Vertex { .. })
        )
    }

    pub(crate) fn vertex_logged_in(&self) -> bool {
        matches!(
            self.0.providers.get("vertex"),
            Some(format::Credential::Vertex {
                tokens: Some(_),
                ..
            })
        )
    }

    pub(crate) fn vertex_endpoint(&self) -> Option<(&str, &str, Option<&str>)> {
        match self.0.providers.get("vertex") {
            Some(format::Credential::Vertex {
                project,
                location,
                quota_project,
                ..
            }) => Some((
                project.as_str(),
                location.as_str(),
                quota_project.as_deref(),
            )),
            _ => None,
        }
    }

    pub(crate) fn api_key(&self, provider: &str) -> Option<&str> {
        match self.0.providers.get(provider) {
            Some(format::Credential::ApiKey { key }) => Some(&key.0),
            _ => None,
        }
    }

    pub(crate) fn redactor(
        &self,
        shape_policy: lattice_redact::ShapePolicy,
    ) -> lattice_redact::Redactor {
        self.0.redactor(shape_policy)
    }

    pub(crate) fn redact(&self, message: &str) -> String {
        self.0.redact(message)
    }

    pub(crate) fn redact_identifier(&self, identifier: &str) -> String {
        self.0.redact_identifier(identifier)
    }
}

#[cfg(test)]
pub(crate) mod tests;
