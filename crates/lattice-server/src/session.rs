// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 当前代会话库的短期门面；不自行打开、创建或替换数据库。
use lattice_conversation::SessionId;
use lattice_session::store::{SessionRead, SessionRecord, SessionStore, SessionUsage, StoreError};
use std::sync::Arc;

pub(crate) use lattice_ipc::RequestConflict;

#[derive(Clone, Debug, thiserror::Error)]
pub enum ApiError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("{0}")]
    Configuration(crate::config_rejection::ConfigRejection),
    #[error("{0}")]
    RequestBudgetExceeded(String),
    #[error("conflict: {0}")]
    Conflict(RequestConflict),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("store unavailable: {0}")]
    StoreUnavailable(String),
    #[error("会话库正在升级，暂不接受访问会话库的请求")]
    StoreUpgrading,
    #[error("session store: {0}")]
    Store(Arc<StoreError>),
    #[error("store worker failed; result unknown")]
    WorkerFailed,
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Context(err) => Self::BadRequest(err.to_string()),
            other => Self::Store(Arc::new(other)),
        }
    }
}
impl From<crate::turn::coordinator::CoordinatorIoError> for ApiError {
    fn from(error: crate::turn::coordinator::CoordinatorIoError) -> Self {
        match error {
            crate::turn::coordinator::CoordinatorIoError::Store(error) => error.into(),
            crate::turn::coordinator::CoordinatorIoError::Worker(_) => Self::WorkerFailed,
        }
    }
}
impl ApiError {
    pub(crate) fn requires_reopen(&self) -> bool {
        match self {
            Self::WorkerFailed => true,
            Self::Store(error) => matches!(
                error.as_ref(),
                StoreError::CommitFailed { .. }
                    | StoreError::WriteDisabled
                    | StoreError::CreationDurabilityUnknown { .. }
            ),
            Self::NotFound(_)
            | Self::BadRequest(_)
            | Self::Configuration(_)
            | Self::RequestBudgetExceeded(_)
            | Self::Conflict(_)
            | Self::Internal(_)
            | Self::Busy(_)
            | Self::StoreUnavailable(_)
            | Self::StoreUpgrading => false,
        }
    }
    /// 失败的写入可能已经生效。禁写在写事务开始前拒绝，确定未生效，不属于此类。
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::WorkerFailed => true,
            Self::Store(error) => matches!(
                error.as_ref(),
                StoreError::CommitFailed { .. } | StoreError::CreationDurabilityUnknown { .. }
            ),
            Self::NotFound(_)
            | Self::BadRequest(_)
            | Self::Configuration(_)
            | Self::RequestBudgetExceeded(_)
            | Self::Conflict(_)
            | Self::Internal(_)
            | Self::Busy(_)
            | Self::StoreUnavailable(_)
            | Self::StoreUpgrading => false,
        }
    }
}
pub(crate) type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone)]
pub struct SessionApi {
    pub(crate) store: Arc<SessionStore>,
    // store 必须先于租约释放，恢复取得排他租约时最后一个旧数据库句柄已退场。
    lease: Option<Arc<crate::stores::StoreLease>>,
}

impl SessionApi {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_store(store: Arc<SessionStore>) -> Self {
        Self { store, lease: None }
    }

    pub(crate) fn leased(store: Arc<SessionStore>, lease: Arc<crate::stores::StoreLease>) -> Self {
        Self {
            store,
            lease: Some(lease),
        }
    }

    pub(crate) fn shutdown(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.lease
            .as_ref()
            .map_or_else(Arc::default, |lease| lease.shutdown.clone())
    }

    pub(crate) fn report_failure(&self, error: &ApiError) {
        if error.requires_reopen()
            && let Some(lease) = &self.lease
            && let Some(manager) = lease.manager.upgrade()
        {
            manager.fail(lease.generation);
        }
    }

    pub(crate) fn with_execution_start<T>(
        &self,
        start: impl FnOnce() -> T,
    ) -> lattice_session::store::Result<T> {
        self.store.with_execution_start(|| {
            if self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.shutdown.load(std::sync::atomic::Ordering::Acquire))
            {
                Err(StoreError::WriteDisabled)
            } else {
                Ok(start())
            }
        })?
    }

    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let api = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(&api)))
                .unwrap_or(Err(ApiError::WorkerFailed));
            if let Err(error) = &result {
                api.report_failure(error);
            }
            result
        })
        .await
        .map_err(|_| ApiError::WorkerFailed)
        .and_then(|result| result);
        if let Err(error) = &result {
            self.report_failure(error);
        }
        result
    }

    /// 整个读事务在阻塞线程内完成，只返回已物化数据。
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&SessionRead) -> lattice_session::store::Result<T> + Send + 'static,
    ) -> Result<T> {
        self.blocking(move |api| Ok(operation(&api.store.begin_read()?)?))
            .await
    }

    pub async fn resolve_session(
        &self,
        prefix: String,
    ) -> std::result::Result<SessionRecord, ApiError> {
        self.blocking(move |api| resolve_session(&api.store.begin_read()?, &prefix))
            .await
    }

    pub async fn usage(&self, prefix: String) -> std::result::Result<SessionUsage, ApiError> {
        self.blocking(move |api| {
            let read = api.store.begin_read()?;
            let id = resolve_session_id(&read, &prefix)?;
            Ok(read.usage(id)?)
        })
        .await
    }
}

/// 歧义诊断最多列出的会话数。
const AMBIGUOUS_LIMIT: usize = 5;

/// 精确身份优先；否则在同一读事务里按前缀做一次范围读取。两条路径都只读身份键，不解码会话记录。
fn resolve_session_id(read: &SessionRead, prefix: &str) -> Result<SessionId> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return Err(ApiError::BadRequest("session ID must not be empty".into()));
    }
    // 完整身份按规范形式只做键查找；同长度的其他键不可能以它为前缀。
    if let Ok(id) = SessionId::parse(prefix)
        && read.session_ids_with_prefix(&id.to_string(), 1)? == [id]
    {
        return Ok(id);
    }
    if prefix.len() < 4 {
        return Err(ApiError::BadRequest(
            "session prefix requires at least four characters".into(),
        ));
    }
    match read
        .session_ids_with_prefix(prefix, AMBIGUOUS_LIMIT)?
        .as_slice()
    {
        [] => Err(ApiError::NotFound(prefix.into())),
        [id] => Ok(*id),
        matches => Err(ApiError::BadRequest(format!(
            "ambiguous session prefix: {}; use more characters",
            matches
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn resolve_session(read: &SessionRead, prefix: &str) -> Result<SessionRecord> {
    Ok(read.session(resolve_session_id(read, prefix)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_conflicts_have_readable_english_messages() {
        for (reason, text) in [
            (RequestConflict::TurnIdUsed, "TurnId is already in use"),
            (RequestConflict::SessionExists, "session already exists"),
            (
                RequestConflict::BindingMismatch,
                "session is bound to another workspace",
            ),
            (RequestConflict::SettingsChanged, "session settings changed"),
            (RequestConflict::PositionChanged, "session position changed"),
        ] {
            assert_eq!(
                ApiError::Conflict(reason).to_string(),
                format!("conflict: {text}")
            );
        }
    }
}
