// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! ChatGPT 与 Vertex AI 共用的 OAuth 令牌生命周期：单飞刷新、登出与移除清理、登录准入与关闭排空。
//!
//! 换码、刷新与撤销的具体动作留在各 provider；代次、在途操作计数与登录提交点只在这里维护。

use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::{
    AuthError, AuthStore, Credentials, ProviderAuthStatus, UpdateError, format,
    oauth::{CancelOnDrop, LoginControl, LoginError, Phase, SensitiveLoginUrl},
};
use crate::LlmError;

/// 刷新完成后一起发布凭据快照与代次。
pub(super) type RefreshResult = Result<(u64, Arc<Credentials>), LlmError>;

pub(super) fn login_failure(label: &str, reason: &str) -> LlmError {
    LlmError::Credential {
        message: format!("{label} login: {reason}"),
    }
}

/// 单个 provider 的生命周期：代次、在途操作计数、写入串行点与登录准入。
pub(super) struct Lifecycle {
    /// `auth.json` 中的 provider 键。
    key: &'static str,
    /// 错误信息里的展示名。
    label: &'static str,
    pub(super) store: AuthStore,
    state: Mutex<State>,
    pub(super) operation: tokio::sync::Mutex<()>,
    changed: Notify,
    #[cfg(test)]
    pub(super) before_login_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct State {
    generation: u64,
    next_flight: u64,
    flight: Option<Arc<Flight>>,
    cleaning: usize,
    active: usize,
    stopped: bool,
    logins_stopped: bool,
    worker_failed: bool,
    blocked_generation: Option<u64>,
    login: Option<Arc<LoginControl>>,
}

struct Flight {
    id: u64,
    generation: u64,
    completion: watch::Receiver<Option<RefreshResult>>,
}

impl Flight {
    async fn wait(&self, life: &Lifecycle) -> RefreshResult {
        let mut completion = self.completion.clone();
        loop {
            if let Some(result) = completion.borrow_and_update().clone() {
                return result;
            }
            completion
                .changed()
                .await
                .map_err(|_| life.error("credential worker failed"))?;
        }
    }
}

struct Worker {
    life: Arc<Lifecycle>,
    work: Work,
    finished: bool,
}

enum Work {
    Refresh(u64),
    Cleanup,
    Login(Arc<LoginControl>),
}

impl Worker {
    fn new(life: Arc<Lifecycle>, work: Work) -> Self {
        Self {
            life,
            work,
            finished: false,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = self.life.state();
        match &self.work {
            Work::Refresh(id) => {
                if state.flight.as_ref().is_some_and(|flight| flight.id == *id) {
                    state.flight = None;
                }
            }
            Work::Cleanup => state.cleaning -= 1,
            Work::Login(login) => {
                if state
                    .login
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, login))
                {
                    state.login = None;
                }
            }
        }
        state.active -= 1;
        if !self.finished {
            state.worker_failed = true;
            state.blocked_generation = Some(state.generation);
        }
        self.life.changed.notify_waiters();
    }
}

impl Lifecycle {
    pub(super) fn new(key: &'static str, label: &'static str, store: AuthStore) -> Arc<Self> {
        Arc::new(Self {
            key,
            label,
            store,
            state: Mutex::default(),
            operation: tokio::sync::Mutex::new(()),
            changed: Notify::new(),
            #[cfg(test)]
            before_login_write: Mutex::new(None),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("OAuth 生命周期状态锁")
    }

    pub(super) fn error(&self, reason: &str) -> LlmError {
        LlmError::Credential {
            message: format!("{}: {reason}", self.label),
        }
    }

    pub(super) fn failure(&self, reason: &str) -> LlmError {
        login_failure(self.label, reason)
    }

    pub(super) fn storage_error(&self, error: AuthError) -> LlmError {
        LlmError::Config {
            message: format!("{} credential storage failed: {error}", self.label),
        }
    }

    pub(super) async fn load(&self) -> Result<Credentials, AuthError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.load())
            .await
            .map_err(|_| AuthError::Internal("credential read worker failed"))?
    }

    /// 仅在本 provider 的记录仍与 `expected` 一致时修改，保留并发写入的其他凭据。
    pub(super) async fn update(
        &self,
        expected: Arc<Credentials>,
        update: impl FnOnce(&mut format::Credential) -> bool + Send + 'static,
    ) -> Result<Arc<Credentials>, UpdateError> {
        let store = self.store.clone();
        let key = self.key;
        tokio::task::spawn_blocking(move || {
            store.update_provider(key, &expected, update).map(Arc::new)
        })
        .await
        .map_err(|_| UpdateError::Storage(AuthError::Internal("credential update worker failed")))?
    }

    /// 仅在本 provider 的记录仍与 `expected` 一致时整条删除。
    pub(super) async fn delete(&self, expected: Arc<Credentials>) -> Result<bool, UpdateError> {
        let store = self.store.clone();
        let key = self.key;
        tokio::task::spawn_blocking(move || store.delete_provider(key, &expected))
            .await
            .map_err(|_| {
                UpdateError::Storage(AuthError::Internal("credential delete worker failed"))
            })?
    }

    /// 刷新开始前核对代次仍然可用。
    pub(super) fn ensure_usable(&self, generation: u64) -> Result<(), LlmError> {
        let state = self.state();
        if state.generation != generation || state.blocked_generation == Some(generation) {
            return Err(self.error("credential generation is no longer usable; sign in again"));
        }
        Ok(())
    }

    pub(super) fn advance_generation(&self) -> u64 {
        let mut state = self.state();
        state.generation += 1;
        state.blocked_generation = None;
        state.generation
    }

    pub(super) fn block(&self, generation: u64) {
        self.state().blocked_generation = Some(generation);
    }

    pub(super) fn unblock(&self) {
        self.state().blocked_generation = None;
    }

    pub(super) async fn failed_update(
        &self,
        generation: u64,
        expected: &Credentials,
        error: UpdateError,
    ) -> LlmError {
        let error = match error {
            UpdateError::Conflict => {
                return self.error("credentials changed during refresh; retry the request");
            }
            UpdateError::Storage(error) => error,
        };
        // rename 后的错误不代表旧记录仍在；重读只核对可见状态，不宣称持久化成功。
        self.block(generation);
        let observation = match self.load().await {
            Ok(current)
                if current.0.providers.get(self.key) == expected.0.providers.get(self.key) =>
            {
                "previous credential record is still visible"
            }
            Ok(_) => "credential record changed; durability was not confirmed",
            Err(_) => "credential record could not be reread",
        };
        LlmError::Config {
            message: crate::transport::bound_diagnostic(&format!(
                "{} credential storage failed: {error}; {observation}; sign in again",
                self.label
            )),
        }
    }

    /// 清理事务的冲突结束后解除阻塞；存储错误原样上抛。
    pub(super) fn cleanup_update_error(&self, error: UpdateError) -> AuthError {
        match error {
            UpdateError::Conflict => {
                self.unblock();
                AuthError::Internal("OAuth credentials changed during operation")
            }
            UpdateError::Storage(error) => error,
        }
    }

    /// 每次使用前取得可用凭据快照与代次；等待者取消不撤销已经接纳的轮换与写回。
    pub(super) async fn access(
        self: &Arc<Self>,
        refresh: impl FnOnce(u64) -> BoxFuture<'static, RefreshResult>,
    ) -> Result<(u64, Arc<Credentials>), LlmError> {
        let flight = {
            let mut state = self.state();
            if state.stopped || state.cleaning != 0 {
                return Err(self.error("credential lifecycle is stopping or signing out"));
            }
            if let Some(flight) = &state.flight {
                flight.clone()
            } else {
                let (completion, receiver) = watch::channel(None);
                state.next_flight += 1;
                let flight = Arc::new(Flight {
                    id: state.next_flight,
                    generation: state.generation,
                    completion: receiver,
                });
                state.flight = Some(flight.clone());
                state.active += 1;
                let work = refresh(flight.generation);
                let life = self.clone();
                let id = flight.id;
                tokio::spawn(async move {
                    let mut worker = Worker::new(life, Work::Refresh(id));
                    let result = work.await;
                    completion.send_replace(Some(result));
                    worker.finished = true;
                });
                flight
            }
        };
        let (generation, credentials) = flight.wait(self).await?;
        let state = self.state();
        if state.generation != generation || state.cleaning != 0 || state.stopped {
            return Err(self.error("credentials changed before use"));
        }
        Ok((generation, credentials))
    }

    /// 目录替换与清理的开始共用状态锁，清理返回后旧响应不能再发布。
    pub(super) fn with_current<T>(
        &self,
        generation: u64,
        reason: &str,
        publish: impl FnOnce() -> T,
    ) -> Result<T, LlmError> {
        let state = self.state();
        if state.generation != generation || state.cleaning != 0 || state.stopped {
            return Err(self.error(reason));
        }
        Ok(publish())
    }

    /// 取消活动登录并等待在途刷新完成，再执行 `run` 的清理事务。
    pub(super) async fn clean<T: Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce() -> BoxFuture<'static, Result<T, AuthError>> + Send + 'static,
    ) -> Result<T, AuthError> {
        let (sender, receiver) = oneshot::channel();
        let (flight, login) = {
            let mut state = self.state();
            if state.stopped {
                return Err(AuthError::Internal("OAuth lifecycle is stopping"));
            }
            state.cleaning += 1;
            state.active += 1;
            (state.flight.clone(), state.login.clone())
        };
        if let Some(login) = login {
            login.cancel();
        }
        let life = self.clone();
        tokio::spawn(async move {
            let mut worker = Worker::new(life.clone(), Work::Cleanup);
            // 先接收可能已轮换的最新材料，再进入清理事务，避免撤销旧 refresh token。
            if let Some(flight) = flight {
                let _ = flight.wait(&life).await;
            }
            let result = run().await;
            let _ = sender.send(result);
            worker.finished = true;
        });
        receiver
            .await
            .map_err(|_| AuthError::Internal("OAuth cleanup worker failed"))?
    }

    /// 停止登录准入并取消活动登录，已接管 Turn 仍可取得 token。
    pub(super) fn stop_logins(&self) {
        let login = {
            let mut state = self.state();
            state.logins_stopped = true;
            state.login.clone()
        };
        if let Some(login) = login {
            login.cancel();
        }
    }

    /// 关闭新操作并排空已接纳的网络操作及必要文件写入。
    pub(super) async fn shutdown(&self) -> Result<(), AuthError> {
        self.stop_logins();
        self.state().stopped = true;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.state();
                if state.active == 0 {
                    return if state.worker_failed {
                        Err(AuthError::Internal("OAuth worker failed"))
                    } else {
                        Ok(())
                    };
                }
            }
            changed.await;
        }
    }

    pub(super) fn check_login(&self, control: &Arc<LoginControl>) -> Result<u64, LoginError> {
        let state = self.state();
        if control.is_cancelled()
            || state.stopped
            || state.logins_stopped
            || state.cleaning != 0
            || !state
                .login
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, control))
        {
            return Err(LoginError::Cancelled);
        }
        Ok(state.generation)
    }

    #[cfg(test)]
    pub(super) fn login_active(&self) -> bool {
        self.state().login.is_some()
    }

    /// 登录准入：同一时刻只有一个登录，`run` 在受监督的任务里执行完整登录流程。
    pub(super) async fn start_login(
        self: &Arc<Self>,
        run: impl FnOnce(
            Arc<LoginControl>,
            mpsc::Receiver<SensitiveLoginUrl>,
            oneshot::Sender<SensitiveLoginUrl>,
        ) -> BoxFuture<'static, Result<ProviderAuthStatus, LoginError>>
        + Send
        + 'static,
    ) -> Result<OAuthLogin, LoginError> {
        let control = Arc::new(LoginControl::new());
        {
            let mut state = self.state();
            if state.stopped || state.logins_stopped || state.cleaning != 0 || state.login.is_some()
            {
                return Err(self
                    .failure("lifecycle is stopping, signing out or already signing in")
                    .into());
            }
            state.login = Some(control.clone());
            state.active += 1;
        }
        let mut startup = CancelOnDrop(Some(control.clone()));
        let (ready, authorization) = oneshot::channel();
        let (input, receiver) = mpsc::channel(1);
        let (completion, result) = watch::channel(None);
        let life = self.clone();
        let worker_control = control.clone();
        tokio::spawn(async move {
            let mut worker = Worker::new(life, Work::Login(worker_control.clone()));
            let outcome = run(worker_control, receiver, ready).await;
            worker.finished = true;
            drop(worker);
            completion.send_replace(Some(outcome));
        });
        let authorization = match authorization.await {
            Ok(url) => url,
            Err(_) => {
                let mut result = result.clone();
                loop {
                    if let Some(outcome) = result.borrow_and_update().clone() {
                        return Err(outcome
                            .err()
                            .unwrap_or_else(|| self.failure("login startup failed").into()));
                    }
                    result
                        .changed()
                        .await
                        .map_err(|_| self.failure("login worker failed"))?;
                }
            }
        };
        // 取消责任从准备 future 交给返回的句柄。
        let login = OAuthLogin {
            label: self.label,
            authorization,
            input,
            completion: result,
            control,
        };
        startup.0.take();
        Ok(login)
    }

    /// 经提交点守卫写入登录结果；`final_commit` 为真时标记登录已发布，之后的取消不再生效。
    pub(super) async fn publish_login(
        self: &Arc<Self>,
        control: &Arc<LoginControl>,
        expected: Arc<Credentials>,
        replacement: format::Credential,
        final_commit: bool,
    ) -> Result<Arc<Credentials>, LoginError> {
        let generation = self.check_login(control)?;
        let life = self.clone();
        let control_write = control.clone();
        let expected_write = expected.clone();
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = life.before_login_write.lock().unwrap().take() {
                gate();
            }
            life.store
                .replace_provider(
                    life.key,
                    &expected_write,
                    replacement,
                    || {
                        let phase = control_write.publication()?;
                        if life.check_login(&control_write).ok() != Some(generation) {
                            return Err(UpdateError::Conflict);
                        }
                        Ok(phase)
                    },
                    |phase| {
                        if final_commit {
                            **phase = Phase::Published;
                        }
                    },
                )
                .map(Arc::new)
        })
        .await
        .map_err(|_| UpdateError::Storage(AuthError::Internal("login write worker failed")))
        .and_then(|result| result);
        match result {
            Ok(credentials) => {
                self.advance_generation();
                Ok(credentials)
            }
            Err(UpdateError::Conflict) if self.check_login(control).is_err() => {
                Err(LoginError::Cancelled)
            }
            Err(UpdateError::Conflict) => Err(self
                .failure("credentials changed during login; start a fresh login")
                .into()),
            Err(UpdateError::Storage(error)) => Err(self
                .failed_update(generation, &expected, UpdateError::Storage(error))
                .await
                .into()),
        }
    }
}

/// 句柄释放即取消未提交的登录；任务由同一个生命周期监督并排空。
pub struct OAuthLogin {
    label: &'static str,
    authorization: SensitiveLoginUrl,
    input: mpsc::Sender<SensitiveLoginUrl>,
    pub(super) completion: watch::Receiver<Option<Result<ProviderAuthStatus, LoginError>>>,
    pub(super) control: Arc<LoginControl>,
}

impl OAuthLogin {
    pub fn authorization_url(&self) -> &SensitiveLoginUrl {
        &self.authorization
    }

    pub async fn submit_callback(&self, url: SensitiveLoginUrl) -> Result<(), LoginError> {
        self.input
            .send(url)
            .await
            .map_err(|_| login_failure(self.label, "login is no longer waiting").into())
    }

    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// 等待结果可以取消后再等待；持有句柄期间登录仍然有效。
    pub async fn wait(&self) -> Result<ProviderAuthStatus, LoginError> {
        let mut receiver = self.completion.clone();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| login_failure(self.label, "login worker failed"))?;
        }
    }
}

impl Drop for OAuthLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}
