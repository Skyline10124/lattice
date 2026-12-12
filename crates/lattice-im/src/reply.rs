// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 首字前 `typing` 状态续发、思考块草稿与流式草稿节流保活、活跃草稿停止按钮映射、最终回复组装、4096 字符三级切分与可靠重试发送。

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use lattice_ipc::{NoticeLevel, PublicTurnOutcome, TurnId};
use lattice_server::{InProcessTurn, InProcessTurnOutcome};
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::{
    identity::ChatKey,
    markdown::{
        RichChunk, pack_rich_chunks, plain_paragraph_chunks, render_markdown_blocks,
        select_rich_draft_tail,
    },
    redact::ImRedactor,
    telegram::{TelegramApiError, TelegramChatAction, TelegramIo},
};

/// Telegram 单条文本消息与草稿正文的最大 Unicode 字符数。
pub(crate) const MAX_TELEGRAM_MESSAGE_CHARS: usize = 4096;

/// 单个对话共享的流式草稿最小刷新间隔（每秒至多 1 条）。
pub(crate) const DRAFT_THROTTLE_INTERVAL: Duration = Duration::from_secs(1);

/// 流式草稿正文未变化时的保活刷新周期。iOS 客户端从最后一次更新起约 20 秒就在本地移除草稿
///（Telegram 文档给出的服务端预览窗口是 30 秒），所以取 15 秒，给网络抖动留余量。
pub(crate) const DRAFT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// 首字到达前的 `sendChatAction("typing")` 刷新周期（早于 Telegram 约 5 秒输入中状态有效期）。
pub(crate) const TYPING_REFRESH_INTERVAL: Duration = Duration::from_secs(4);

const MIN_TYPING_GAP: Duration = Duration::from_secs(1);
const MAX_TYPING_BACKOFF: Duration = Duration::from_secs(30);

const INITIAL_SEND_BACKOFF: Duration = Duration::from_millis(200);
const MAX_SEND_BACKOFF: Duration = Duration::from_secs(30);

const THINKING_DRAFT_HTML: &str = "<tg-thinking>思考中…</tg-thinking>";

/// 截取纯文本草稿的末尾至多 4096 个 Unicode 字符。
pub(crate) fn truncate_plain_draft_tail(text: &str) -> String {
    let start = text
        .char_indices()
        .rev()
        .nth(MAX_TELEGRAM_MESSAGE_CHARS - 1)
        .map_or(0, |(index, _)| index);
    text[start..].to_owned()
}

#[derive(Debug, PartialEq, Eq)]
enum DraftPayload {
    Rich(String),
    Plain(String),
}

#[derive(Debug, PartialEq, Eq)]
struct PreparedDraft {
    payload: DraftPayload,
    has_assistant_text: bool,
}

impl PreparedDraft {
    fn was_rich(&self) -> bool {
        matches!(self.payload, DraftPayload::Rich(_))
    }

    async fn send(
        &self,
        io: &dyn TelegramIo,
        chat: &ChatKey,
        draft_id: i64,
    ) -> Result<(), TelegramApiError> {
        match &self.payload {
            DraftPayload::Rich(html) => {
                io.send_rich_message_draft(chat, draft_id, html, true).await
            }
            DraftPayload::Plain(text) => io.send_message_draft(chat, draft_id, text, true).await,
        }
    }
}

fn random_nonzero_draft_id() -> i64 {
    loop {
        let candidate = ((uuid::Uuid::new_v4().as_u128() as u32) & 0x7fff_ffff) as i64;
        if candidate > 0 {
            return candidate;
        }
    }
}

/// 内存中维护本实例发起的活跃轮次草稿映射 `(ChatKey, draft_id) -> TurnId`。
///
/// 每轮草稿编号由操作系统随机源生成正 31 位非零整数，避免重启或重新挂载后新实例从固定起点分配而与旧实例迟到停止按钮碰撞。
#[derive(Default)]
pub(crate) struct ActiveDrafts {
    entries: StdMutex<BTreeMap<(ChatKey, i64), TurnId>>,
}

impl ActiveDrafts {
    /// 为本实例新接受的轮次分配随机非零 `draft_id` 并登记映射，返回守卫在轮次结束时自动清理。
    pub(crate) fn register(self: &Arc<Self>, chat: ChatKey, turn_id: TurnId) -> DraftLease {
        let mut guard = self.entries.lock().expect("活跃草稿映射锁不应中毒");
        let draft_id = loop {
            let candidate = random_nonzero_draft_id();
            if !guard.contains_key(&(chat.clone(), candidate)) {
                break candidate;
            }
        };
        guard.insert((chat.clone(), draft_id), turn_id);
        drop(guard);
        DraftLease {
            registry: Arc::clone(self),
            chat,
            draft_id,
        }
    }

    /// 按对话与 `draft_id` 查找本实例正在执行的 `TurnId`。
    pub(crate) fn lookup(&self, chat: &ChatKey, draft_id: i64) -> Option<TurnId> {
        if draft_id <= 0 {
            return None;
        }
        self.entries
            .lock()
            .expect("活跃草稿映射锁不应中毒")
            .get(&(chat.clone(), draft_id))
            .copied()
    }
}

/// 绑定单轮生命周期的活跃草稿登记守卫，释放时仅移除本轮自身的 `draft_id`。
pub(crate) struct DraftLease {
    registry: Arc<ActiveDrafts>,
    chat: ChatKey,
    draft_id: i64,
}

impl DraftLease {
    pub(crate) fn draft_id(&self) -> i64 {
        self.draft_id
    }
}

impl Drop for DraftLease {
    fn drop(&mut self) {
        self.registry
            .entries
            .lock()
            .expect("活跃草稿映射锁不应中毒")
            .remove(&(self.chat.clone(), self.draft_id));
    }
}

#[derive(Clone, Copy, Default)]
enum DeadlineBound {
    #[default]
    Ready,
    Until(tokio::time::Instant),
    Indefinite,
}

/// 按 `ChatKey` 共享的 1 秒草稿节流表：同一对话下新旧会话的轮次共同遵守每秒至多 1 条限制。
#[derive(Default)]
pub(crate) struct ChatDraftThrottleMap {
    chats: StdMutex<BTreeMap<ChatKey, Arc<AsyncMutex<DeadlineBound>>>>,
}

impl ChatDraftThrottleMap {
    fn bucket(&self, chat: &ChatKey) -> Arc<AsyncMutex<DeadlineBound>> {
        let mut guard = self.chats.lock().expect("草稿节流表锁不应中毒");
        Arc::clone(
            guard
                .entry(chat.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(DeadlineBound::Ready))),
        )
    }

    async fn earliest_allowed(&self, chat: &ChatKey) -> Option<tokio::time::Instant> {
        let bucket = self.bucket(chat);
        let guard = bucket.lock().await;
        let now = tokio::time::Instant::now();
        match *guard {
            DeadlineBound::Ready => Some(now),
            DeadlineBound::Until(until) if until > now => Some(until),
            DeadlineBound::Until(_) => Some(now),
            DeadlineBound::Indefinite => None,
        }
    }

    async fn try_claim_now(&self, chat: &ChatKey) -> bool {
        let bucket = self.bucket(chat);
        let mut guard = bucket.lock().await;
        let now = tokio::time::Instant::now();
        match *guard {
            DeadlineBound::Indefinite => return false,
            DeadlineBound::Until(until) if until > now => return false,
            DeadlineBound::Ready | DeadlineBound::Until(_) => {}
        }
        *guard = DeadlineBound::Until(now + DRAFT_THROTTLE_INTERVAL);
        true
    }

    async fn record_rate_limit(&self, chat: &ChatKey, retry_until: Option<tokio::time::Instant>) {
        let bucket = self.bucket(chat);
        let mut guard = bucket.lock().await;
        *guard = match (*guard, retry_until) {
            (DeadlineBound::Indefinite, _) | (_, None) => DeadlineBound::Indefinite,
            (DeadlineBound::Until(existing), Some(until)) if existing > until => {
                DeadlineBound::Until(existing)
            }
            (_, Some(until)) => DeadlineBound::Until(until),
        };
    }
}

#[derive(Clone, Copy, Default)]
struct TypingBucket {
    soft_until: Option<tokio::time::Instant>,
    rate_limit: DeadlineBound,
}

impl TypingBucket {
    fn earliest_allowed(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        let rate_floor = match self.rate_limit {
            DeadlineBound::Ready => now,
            DeadlineBound::Until(until) => until.max(now),
            DeadlineBound::Indefinite => return None,
        };
        Some(match self.soft_until {
            Some(soft) if soft > rate_floor => soft,
            _ => rate_floor,
        })
    }
}

/// 按 `ChatKey` 共享的 `sendChatAction("typing")` 节流与限流表（与草稿 1 秒节流相互独立）。
///
/// - `soft_until` 在正常刷新间协调同对话并发轮次（每 4 秒至多 1 次），并在本对话送出最终消息后清除
///   （Telegram 收到普通消息会自动清除客户端的输入中横幅，便于下一轮立即显示反馈）；
/// - `rate_limit` 仅记录 HTTP `429` 服务端 `retry_after`，不受最终消息清除影响。
#[derive(Default)]
pub(crate) struct ChatTypingThrottleMap {
    chats: StdMutex<BTreeMap<ChatKey, Arc<AsyncMutex<TypingBucket>>>>,
}

impl ChatTypingThrottleMap {
    fn bucket(&self, chat: &ChatKey) -> Arc<AsyncMutex<TypingBucket>> {
        let mut guard = self.chats.lock().expect("typing 节流表锁不应中毒");
        Arc::clone(
            guard
                .entry(chat.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(TypingBucket::default()))),
        )
    }

    async fn earliest_allowed(&self, chat: &ChatKey) -> Option<tokio::time::Instant> {
        let bucket = self.bucket(chat);
        let guard = bucket.lock().await;
        guard.earliest_allowed(tokio::time::Instant::now())
    }

    async fn try_claim_now(&self, chat: &ChatKey) -> Option<tokio::time::Instant> {
        let bucket = self.bucket(chat);
        let mut guard = bucket.lock().await;
        let now = tokio::time::Instant::now();
        let allowed = guard.earliest_allowed(now)?;
        if allowed > now {
            return None;
        }
        match now.checked_add(TYPING_REFRESH_INTERVAL) {
            Some(next) => guard.soft_until = Some(next),
            None => guard.rate_limit = DeadlineBound::Indefinite,
        }
        Some(now)
    }

    async fn record_success(
        &self,
        chat: &ChatKey,
        started_at: tokio::time::Instant,
        completed_at: tokio::time::Instant,
    ) {
        let bucket = self.bucket(chat);
        let mut guard = bucket.lock().await;
        let next_soft = match (
            started_at.checked_add(TYPING_REFRESH_INTERVAL),
            completed_at.checked_add(MIN_TYPING_GAP),
        ) {
            (Some(by_start), Some(by_finish)) => by_start.max(by_finish),
            _ => {
                guard.rate_limit = DeadlineBound::Indefinite;
                return;
            }
        };
        if guard.soft_until.is_none_or(|existing| next_soft > existing) {
            guard.soft_until = Some(next_soft);
        }
    }

    async fn record_rate_limit(&self, chat: &ChatKey, retry_until: Option<tokio::time::Instant>) {
        let bucket = self.bucket(chat);
        let mut guard = bucket.lock().await;
        guard.rate_limit = match (guard.rate_limit, retry_until) {
            (DeadlineBound::Indefinite, _) | (_, None) => DeadlineBound::Indefinite,
            (DeadlineBound::Until(existing), Some(until)) if existing > until => {
                DeadlineBound::Until(existing)
            }
            (_, Some(until)) => DeadlineBound::Until(until),
        };
    }

    /// 在向指定对话成功发送最终消息后清除软冷却，保留任何未到期的 `429` 限流截止时间。
    pub(crate) async fn clear_soft_cooldown(&self, chat: &ChatKey) {
        let existing = self
            .chats
            .lock()
            .expect("typing 节流表锁不应中毒")
            .get(chat)
            .cloned();
        if let Some(bucket) = existing {
            bucket.lock().await.soft_until = None;
        }
    }
}

/// 绑定单轮（含媒体下载阶段）`typing` 状态续发任务的生命周期守卫；释放时立即取消续发与在途请求。
pub(crate) struct TypingLease {
    cancel_tx: watch::Sender<bool>,
}

impl TypingLease {
    pub(crate) fn new() -> (Self, watch::Receiver<bool>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        (Self { cancel_tx }, cancel_rx)
    }
}

impl Drop for TypingLease {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}

async fn wait_cancel_or_stop(cancel: &mut watch::Receiver<bool>, stop: &mut watch::Receiver<bool>) {
    tokio::select! {
        biased;
        _ = wait_stop_signal(cancel) => {}
        _ = wait_stop_signal(stop) => {}
    }
}

/// 尽力而为地周期性推送 `sendChatAction("typing")`（每 4 秒刷新，早于 Telegram 约 5 秒有效期）。
///
/// - 收到 `TypingLease` 释放信号（发出首个含正文的草稿、下载/提交被拒或轮次结束）或组件停机信号时立即退出并取消在途请求；
/// - 遇 `429`（完整遵守服务端 `retry_after`）或 `5xx`/传输错误按指数退避（`4s..=30s`）仅记调试日志，不阻塞主流程；
/// - 遇 `400`/`401`/`403`/`404` 不可重试错误记调试日志并结束本轮续发，不影响草稿与最终回复投递。
pub(crate) async fn drive_typing_loop(
    chat: &ChatKey,
    io: &dyn TelegramIo,
    throttles: &ChatTypingThrottleMap,
    mut cancel: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
) {
    let mut consecutive_failures: u32 = 0;
    let mut backoff = DeadlineBound::Ready;

    loop {
        if *cancel.borrow() || *stop.borrow() {
            return;
        }

        let Some(allowed_at) = throttles.earliest_allowed(chat).await else {
            wait_cancel_or_stop(&mut cancel, &mut stop).await;
            return;
        };
        let deadline = match backoff {
            DeadlineBound::Ready => allowed_at,
            DeadlineBound::Until(until) => allowed_at.max(until),
            DeadlineBound::Indefinite => {
                wait_cancel_or_stop(&mut cancel, &mut stop).await;
                return;
            }
        };

        if tokio::time::Instant::now() < deadline {
            tokio::select! {
                biased;
                _ = wait_cancel_or_stop(&mut cancel, &mut stop) => return,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            continue;
        }

        let Some(started_at) = throttles.try_claim_now(chat).await else {
            continue;
        };

        let send_res = tokio::select! {
            biased;
            _ = wait_cancel_or_stop(&mut cancel, &mut stop) => return,
            res = io.send_chat_action(chat, TelegramChatAction::Typing) => res,
        };

        match send_res {
            Ok(()) => {
                consecutive_failures = 0;
                backoff = DeadlineBound::Ready;
                throttles
                    .record_success(chat, started_at, tokio::time::Instant::now())
                    .await;
            }
            Err(
                TelegramApiError::Rejected { status, diagnostic }
                | TelegramApiError::UnauthorizedOrInvalid { status, diagnostic },
            ) => {
                tracing::debug!(
                    chat = %chat,
                    status,
                    diagnostic = %diagnostic,
                    "Telegram sendChatAction 返回不可重试错误，停止本轮 typing 提示"
                );
                return;
            }
            Err(err) => {
                let completed_at = tokio::time::Instant::now();
                let shift = consecutive_failures.min(4);
                consecutive_failures = consecutive_failures.saturating_add(1);
                let exp_backoff = TYPING_REFRESH_INTERVAL
                    .saturating_mul(1u32 << shift)
                    .min(MAX_TYPING_BACKOFF);
                let wait = match &err {
                    TelegramApiError::RateLimited {
                        retry_after: Some(ra),
                        ..
                    } => {
                        throttles
                            .record_rate_limit(chat, completed_at.checked_add(*ra))
                            .await;
                        (*ra).max(exp_backoff)
                    }
                    _ => exp_backoff,
                };
                backoff = match completed_at.checked_add(wait) {
                    Some(until) => DeadlineBound::Until(until),
                    None => DeadlineBound::Indefinite,
                };
                let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
                tracing::debug!(
                    chat = %chat,
                    wait_ms,
                    diagnostic = %err.diagnostic(),
                    "推送 Telegram typing 状态失败，退避后等待后续刷新"
                );
            }
        }
    }
}

pub(crate) async fn wait_stop_signal(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// 等待指定退避时长或停机信号：等待期满返回 `true`；收到停机信号（或 `wait` 超出 `Instant` 表示范围后等待停机唤醒）返回 `false`。
pub(crate) async fn sleep_or_stop(wait: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    let Some(deadline) = tokio::time::Instant::now().checked_add(wait) else {
        wait_stop_signal(stop).await;
        return false;
    };
    tokio::select! {
        biased;
        _ = wait_stop_signal(stop) => false,
        _ = tokio::time::sleep_until(deadline) => true,
    }
}

/// 单轮草稿节流、思考块草稿、重试清空与 15 秒保活状态机。
///
/// - **思考块草稿**：轮次刚被接受且尚未产出可见正文时，以 `latest_text = ""`、`dirty = true` 立即推送一次
///   `sendRichMessageDraft` 的思考块与 `can_stop = true`，展示客户端原生思考占位与停止按钮并按 15 秒保活；
///   若首次发送前已有就绪的非空正文，则直接发送该正文。
/// - **清空更新**：模型重试或步骤切换产生空快照 `""` 时，回到思考块，替换失败尝试残留正文。
/// - **成功保活与失败退避分离**：成功请求按**发起时刻** `started_at` 计算 15 秒保活（避免慢请求把耗时叠加到刷新周期而越过 iOS 客户端约 20 秒的草稿过期时间）；
///   失败请求不立即重试，按指数退避（及 429 `retry_after`）延迟后续发送，并在保活窗口已过时以失败完成时刻起算下一轮保活，避免慢超时后紧循环。
struct DraftPacer<'a> {
    chat: &'a ChatKey,
    draft_id: i64,
    throttles: &'a ChatDraftThrottleMap,
    latest_text: String,
    dirty: bool,
    plain_only: bool,
    last_sent_at: Option<tokio::time::Instant>,
    consecutive_failures: u32,
    backoff: DeadlineBound,
}

impl<'a> DraftPacer<'a> {
    fn new(chat: &'a ChatKey, draft_id: i64, throttles: &'a ChatDraftThrottleMap) -> Self {
        Self {
            chat,
            draft_id,
            throttles,
            latest_text: String::new(),
            dirty: true,
            plain_only: false,
            last_sent_at: None,
            consecutive_failures: 0,
            backoff: DeadlineBound::Ready,
        }
    }

    fn record_snapshot(&mut self, text: String) {
        if self.latest_text != text {
            self.latest_text = text;
            self.dirty = true;
        }
    }

    async fn next_deadline(&self) -> Option<tokio::time::Instant> {
        let allowed_at = self.throttles.earliest_allowed(self.chat).await?;
        let floor = match self.backoff {
            DeadlineBound::Ready => allowed_at,
            DeadlineBound::Until(until) => allowed_at.max(until),
            DeadlineBound::Indefinite => return None,
        };
        if self.dirty {
            Some(floor)
        } else if let Some(sent_at) = self.last_sent_at {
            let keepalive_at = sent_at.checked_add(DRAFT_KEEPALIVE_INTERVAL)?;
            Some(keepalive_at.max(floor))
        } else {
            None
        }
    }

    async fn prepare_send(&mut self) -> Option<(PreparedDraft, tokio::time::Instant)> {
        match self.backoff {
            DeadlineBound::Ready => {}
            DeadlineBound::Until(until) if tokio::time::Instant::now() >= until => {}
            DeadlineBound::Until(_) | DeadlineBound::Indefinite => return None,
        }
        if !self.throttles.try_claim_now(self.chat).await {
            return None;
        }
        let started_at = tokio::time::Instant::now();
        let preview = if self.plain_only {
            let has_assistant_text = !self.latest_text.trim().is_empty();
            let text = if has_assistant_text {
                truncate_plain_draft_tail(&self.latest_text)
            } else {
                String::new()
            };
            PreparedDraft {
                payload: DraftPayload::Plain(text),
                has_assistant_text,
            }
        } else {
            match select_rich_draft_tail(&self.latest_text) {
                Some(html) => PreparedDraft {
                    payload: DraftPayload::Rich(html),
                    has_assistant_text: true,
                },
                None => PreparedDraft {
                    payload: DraftPayload::Rich(THINKING_DRAFT_HTML.into()),
                    has_assistant_text: false,
                },
            }
        };
        self.dirty = false;
        Some((preview, started_at))
    }

    async fn finish_send(
        &mut self,
        started_at: tokio::time::Instant,
        was_rich: bool,
        res: Result<(), TelegramApiError>,
    ) {
        match res {
            Ok(()) => {
                self.last_sent_at = Some(started_at);
                self.consecutive_failures = 0;
                self.backoff = DeadlineBound::Ready;
            }
            Err(err) => {
                let completed_at = tokio::time::Instant::now();
                if self
                    .last_sent_at
                    .is_none_or(|sent_at| completed_at >= sent_at + DRAFT_KEEPALIVE_INTERVAL)
                {
                    self.last_sent_at = Some(completed_at);
                }
                if was_rich && matches!(err, TelegramApiError::Rejected { status: 400, .. }) {
                    self.plain_only = true;
                    self.dirty = true;
                    tracing::debug!(
                        chat = %self.chat,
                        draft_id = self.draft_id,
                        diagnostic = %err.diagnostic(),
                        "Telegram 拒收富消息草稿（HTTP 400），本轮后续草稿降级为纯文本"
                    );
                }
                let shift = self.consecutive_failures.min(5);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let exp_backoff = DRAFT_THROTTLE_INTERVAL
                    .saturating_mul(1u32 << shift)
                    .min(DRAFT_KEEPALIVE_INTERVAL);
                let wait = match &err {
                    TelegramApiError::RateLimited {
                        retry_after: Some(ra),
                        ..
                    } => {
                        self.throttles
                            .record_rate_limit(self.chat, completed_at.checked_add(*ra))
                            .await;
                        (*ra).max(exp_backoff)
                    }
                    _ => exp_backoff,
                };
                self.backoff = match completed_at.checked_add(wait) {
                    Some(until) => DeadlineBound::Until(until),
                    None => DeadlineBound::Indefinite,
                };
                let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
                tracing::debug!(
                    chat = %self.chat,
                    draft_id = self.draft_id,
                    wait_ms,
                    diagnostic = %err.diagnostic(),
                    "推送 Telegram 草稿失败，退避后等待后续刷新"
                );
            }
        }
    }
}

/// 非阻塞排空 `turn` 当前已就绪的全部草稿快照；若轮次已收尾或会话库停写则返回 `false`。
fn drain_ready_turn_updates(turn: &mut InProcessTurn, pacer: &mut DraftPacer<'_>) -> bool {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    loop {
        let mut fut = std::pin::pin!(turn.next_draft());
        match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(Some(text)) => pacer.record_snapshot(text),
            std::task::Poll::Ready(None) => return false,
            std::task::Poll::Pending => return true,
        }
    }
}

/// 驱动单轮流式草稿推送：接单后立即发送思考块草稿（若已有非空正文则直接发送该正文），
/// 合并节流窗口内的中间快照，并在无新增量时每 15 秒保活刷新。
///
/// 首次成功发出**含正文**草稿后立即释放 `typing` 守卫停止输入中续发；若轮次在发出含正文的草稿前结束或收到停机信号，
/// 退出时自动释放 `typing` 守卫并取消在途慢草稿请求，确保最终回复不被阻塞。
/// 草稿发送失败仅记录调试日志且不重试，等待下一次正文更新或保活周期刷新。
pub(crate) async fn drive_turn_drafts(
    turn: &mut InProcessTurn,
    chat: &ChatKey,
    draft_id: i64,
    io: &dyn TelegramIo,
    throttles: &ChatDraftThrottleMap,
    typing: TypingLease,
    mut stop: watch::Receiver<bool>,
) {
    let mut pacer = DraftPacer::new(chat, draft_id, throttles);
    let mut typing = Some(typing);

    loop {
        if *stop.borrow() || !drain_ready_turn_updates(turn, &mut pacer) {
            return;
        }

        let Some(deadline) = pacer.next_deadline().await else {
            tokio::select! {
                _ = wait_stop_signal(&mut stop) => return,
                next = turn.next_draft() => match next {
                    Some(text) => pacer.record_snapshot(text),
                    None => return,
                },
            }
            continue;
        };

        if tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = wait_stop_signal(&mut stop) => return,
                next = turn.next_draft() => match next {
                    Some(text) => pacer.record_snapshot(text),
                    None => return,
                },
                _ = tokio::time::sleep_until(deadline) => {}
            }
            continue;
        }

        let Some((preview, started_at)) = pacer.prepare_send().await else {
            continue;
        };

        let mut send_fut = std::pin::pin!(preview.send(io, chat, draft_id));
        let send_res = loop {
            tokio::select! {
                biased;
                _ = wait_stop_signal(&mut stop) => return,
                next = turn.next_draft() => match next {
                    Some(text) => pacer.record_snapshot(text),
                    None => return,
                },
                res = &mut send_fut => break res,
            }
        };

        if send_res.is_ok() && preview.has_assistant_text {
            typing.take();
        }
        pacer
            .finish_send(started_at, preview.was_rich(), send_res)
            .await;
    }
}

/// 组装轮次结束后的最终回复：将助手正文按 GFM Markdown 投影为 Telegram HTML，
/// 携带结局说明或非 Completed 终态时在末尾以转义文本附一行脱敏后的中文说明，不附用量。
pub(crate) fn compose_final_reply(
    outcome: &InProcessTurnOutcome,
    redactor: &ImRedactor,
) -> Vec<RichChunk> {
    let blocks = match outcome.detail.summary.outcome {
        PublicTurnOutcome::Completed => {
            let body = render_markdown_blocks(&outcome.assistant_text);
            if let Some(notice) = &outcome.detail.summary.notice {
                let detail = redactor.sanitize_single_line(&notice.text);
                if !detail.is_empty() {
                    let note = match notice.level {
                        NoticeLevel::Warn => format!("［警告：{detail}］"),
                        NoticeLevel::Error => format!("［错误：{detail}］"),
                        NoticeLevel::Info => format!("［{detail}］"),
                    };
                    return pack_rich_chunks(append_outcome_note(body, &note));
                }
            }
            if body.is_empty() {
                plain_paragraph_chunks("（本轮已完成，模型未输出文本正文）")
            } else {
                body
            }
        }
        PublicTurnOutcome::Cancelled => {
            let detail = extract_raw_outcome_detail(outcome)
                .map(|raw| redactor.sanitize_single_line(raw))
                .unwrap_or_default();
            let note = if detail.is_empty() {
                "［本轮已取消］".to_owned()
            } else {
                format!("［本轮已取消：{detail}］")
            };
            append_stopped_outcome_note(outcome, &note)
        }
        PublicTurnOutcome::Failed => {
            let formatted = extract_raw_outcome_detail(outcome)
                .map(|raw| {
                    crate::command::format_backend_image_rejection(raw, redactor)
                        .unwrap_or_else(|| redactor.sanitize_single_line(raw))
                })
                .unwrap_or_default();
            let note = if formatted.is_empty() {
                "［本轮执行失败］".to_owned()
            } else {
                format!("［本轮执行失败：{formatted}］")
            };
            append_stopped_outcome_note(outcome, &note)
        }
    };
    pack_rich_chunks(blocks)
}

fn append_stopped_outcome_note(outcome: &InProcessTurnOutcome, note: &str) -> Vec<RichChunk> {
    if outcome.assistant_text.is_empty()
        && let Some(step) = outcome.detail.steps.last()
        && let Some(partial) = step
            .attempts
            .iter()
            .rev()
            .find_map(|attempt| match &attempt.end {
                lattice_ipc::AttemptEndDetail::Stopped {
                    partial_text: Some(text),
                    ..
                } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
    {
        // 正文可能在 Markdown 标记中间中断，尾注单独转义，避免被正文格式吞没。
        return append_outcome_note(
            render_markdown_blocks(partial),
            &format!("［回复已中断，内容不完整］\n{note}"),
        );
    }
    append_outcome_note(render_markdown_blocks(&outcome.assistant_text), note)
}

fn extract_raw_outcome_detail(outcome: &InProcessTurnOutcome) -> Option<&str> {
    if let Some(diag) = &outcome.diagnostic
        && diag
            .message
            .chars()
            .any(|ch| !ch.is_control() && !ch.is_whitespace())
    {
        return Some(&diag.message);
    }
    if let Some(notice) = &outcome.detail.summary.notice
        && notice
            .text
            .chars()
            .any(|ch| !ch.is_control() && !ch.is_whitespace())
    {
        return Some(&notice.text);
    }
    None
}

fn append_outcome_note(mut body: Vec<RichChunk>, note: &str) -> Vec<RichChunk> {
    body.extend(plain_paragraph_chunks(note));
    body
}

/// 将任意非空回复无损切分为每段 `1..=4096` 个 Unicode 字符的有序消息序列（拼接所有分片精确还原原文）。
///
/// 切分优先级：段落边界（`\n\n`） -> 行边界（`\n`） -> 4096 字符硬切。
pub(crate) fn split_message_chunks(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        if remaining.chars().count() <= MAX_TELEGRAM_MESSAGE_CHARS {
            chunks.push(remaining.to_owned());
            break;
        }

        let window_end = nth_char_byte_index(remaining, MAX_TELEGRAM_MESSAGE_CHARS);
        let window = &remaining[..window_end];

        if let Some(para_pos) = window.rfind("\n\n") {
            let split_at = para_pos + 2;
            if !window[..split_at].trim().is_empty() {
                chunks.push(window[..split_at].to_owned());
                remaining = &remaining[split_at..];
                continue;
            }
        }

        if let Some(line_pos) = window.rfind('\n') {
            let split_at = line_pos + 1;
            if !window[..split_at].trim().is_empty() {
                chunks.push(window[..split_at].to_owned());
                remaining = &remaining[split_at..];
                continue;
            }
        }

        chunks.push(window.to_owned());
        remaining = &remaining[window_end..];
    }

    chunks
}

fn nth_char_byte_index(text: &str, max_chars: usize) -> usize {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => idx,
        None => text.len(),
    }
}

/// 可靠发送整段或多段文本的最终结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendDisposition {
    /// 全部切片已由 Telegram 接收。
    Delivered,
    /// Telegram 返回 HTTP 400 或 403 明确拒收，不再重试，调用方可推进台账为 `Delivered`。
    PlatformRejected,
}

/// 发送过程被组件停止信号打断，尚未完成投递（关联台账须保留原相位以便下次补发）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SendInterrupted;

async fn send_chunk_reliably(
    io: &dyn TelegramIo,
    chat: &ChatKey,
    text: &str,
    rich: bool,
    stop: &mut watch::Receiver<bool>,
) -> Result<Result<(), TelegramApiError>, SendInterrupted> {
    let mut backoff = INITIAL_SEND_BACKOFF;
    loop {
        if *stop.borrow() {
            return Err(SendInterrupted);
        }
        let send = async {
            if rich {
                io.send_rich_message(chat, text).await
            } else {
                io.send_message(chat, text).await
            }
        };
        let send_res = tokio::select! {
            _ = wait_stop_signal(stop) => return Err(SendInterrupted),
            res = send => res,
        };

        match send_res {
            Ok(()) => return Ok(Ok(())),
            Err(TelegramApiError::Rejected { status, diagnostic }) => {
                if !rich || status != 400 {
                    tracing::warn!(chat = %chat, status, diagnostic = %diagnostic, "Telegram 拒收回复消息，视为平台拒收终态");
                }
                return Ok(Err(TelegramApiError::Rejected { status, diagnostic }));
            }
            Err(TelegramApiError::RateLimited {
                retry_after,
                diagnostic,
            }) => {
                let wait = retry_after.unwrap_or(backoff);
                let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
                tracing::warn!(
                    chat = %chat,
                    wait_ms,
                    diagnostic = %diagnostic,
                    "Telegram 发送消息触发限流，退避后重试"
                );
                if !sleep_or_stop(wait, stop).await {
                    return Err(SendInterrupted);
                }
                backoff = backoff.saturating_mul(2).min(MAX_SEND_BACKOFF);
            }
            Err(
                TelegramApiError::Retryable { diagnostic }
                | TelegramApiError::UnauthorizedOrInvalid { diagnostic, .. },
            ) => {
                let wait_ms = u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX);
                tracing::warn!(
                    chat = %chat,
                    wait_ms,
                    diagnostic = %diagnostic,
                    "Telegram 发送消息失败，退避后重试"
                );
                if !sleep_or_stop(backoff, stop).await {
                    return Err(SendInterrupted);
                }
                backoff = backoff.saturating_mul(2).min(MAX_SEND_BACKOFF);
            }
        }
    }
}

/// 按 4096 规则切分并按序可靠发送纯文本（用于命令回执、错误与拒绝提示）：
/// 对 `429`（完整保留服务端 `retry_after`）与 `5xx`/传输错误退避重试，对 `400`/`403` 记警告并终止。
pub(crate) async fn send_text_reliably(
    io: &dyn TelegramIo,
    chat: &ChatKey,
    text: &str,
    mut stop: watch::Receiver<bool>,
) -> Result<SendDisposition, SendInterrupted> {
    let chunks = split_message_chunks(text);
    for chunk in &chunks {
        if send_chunk_reliably(io, chat, chunk, false, &mut stop)
            .await?
            .is_err()
        {
            return Ok(SendDisposition::PlatformRejected);
        }
    }
    Ok(SendDisposition::Delivered)
}

/// 逐片发送富消息；仅被 HTTP 400 拒收的分片按纯文本上限拆开降级发送。
pub(crate) async fn send_rich_reliably(
    io: &dyn TelegramIo,
    chat: &ChatKey,
    chunks: &[RichChunk],
    mut stop: watch::Receiver<bool>,
) -> Result<SendDisposition, SendInterrupted> {
    for chunk in chunks {
        match send_chunk_reliably(io, chat, &chunk.html, true, &mut stop).await? {
            Ok(()) => {}
            Err(TelegramApiError::Rejected {
                status: 400,
                diagnostic,
            }) => {
                tracing::warn!(chat = %chat, diagnostic = %diagnostic, "Telegram 拒收富消息分片，改用纯文本发送");
                if send_text_reliably(io, chat, &chunk.plain, stop.clone()).await?
                    == SendDisposition::PlatformRejected
                {
                    return Ok(SendDisposition::PlatformRejected);
                }
            }
            Err(_) => return Ok(SendDisposition::PlatformRejected),
        }
    }
    Ok(SendDisposition::Delivered)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use chrono::Utc;
    use lattice_ipc::{
        AgentName, CostSummary, LocalError, LocalErrorKind, NodeId, Notice, NoticeLevel,
        StepProgress, TokenSummary, TurnDetail, TurnSummary, UsageCompleteness, UsageSummary,
    };
    use lattice_server::ImToken;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        identity::{new_session_id, new_turn_id},
        telegram::TelegramPollBatch,
    };

    #[test]
    fn splits_4096_preferring_paragraphs_then_lines_then_multibyte_chars_without_losing_newlines() {
        // 1. 段落边界切分优先且完整保留分隔换行
        let p1 = "甲".repeat(2500);
        let p2 = "乙".repeat(1500);
        let p3 = "丙".repeat(1200);
        let para_text = format!("{p1}\n\n{p2}\n\n{p3}");
        let para_chunks = split_message_chunks(&para_text);
        assert_eq!(para_chunks.len(), 2, "前两段合起来不足 4096 时应合并为首条");
        assert_eq!(para_chunks[0], format!("{p1}\n\n{p2}\n\n"));
        assert_eq!(para_chunks[1], p3);
        assert_eq!(para_chunks.concat(), para_text, "段落切分拼接必须还原原文");
        assert!(para_chunks.iter().all(|c| c.chars().count() <= 4096));

        // 核对接近 4096 边界的段落分隔反例：4090 个“甲” + 两个换行 + 10 个“乙”（共 4102 字符）
        let edge_para = format!("{}\n\n{}", "甲".repeat(4090), "乙".repeat(10));
        let edge_chunks = split_message_chunks(&edge_para);
        assert_eq!(edge_chunks.len(), 2);
        assert_eq!(edge_chunks.concat().chars().count(), 4102);
        assert_eq!(edge_chunks.concat(), edge_para);

        // 2. 单段超长时退化为行边界切分且完整保留换行符
        let l1 = "丁".repeat(2200);
        let l2 = "戊".repeat(1800);
        let l3 = "己".repeat(1500);
        let line_text = format!("{l1}\n{l2}\n{l3}");
        let line_chunks = split_message_chunks(&line_text);
        assert_eq!(line_chunks.len(), 2);
        assert_eq!(line_chunks[0], format!("{l1}\n{l2}\n"));
        assert_eq!(line_chunks[1], l3);
        assert_eq!(line_chunks.concat(), line_text, "行切分拼接必须还原原文");

        // 3. 前置空白换行不产生纯空白孤立消息，同时拼接还原原文
        let leading_nl = format!("\n\n{}", "庚".repeat(5000));
        let leading_chunks = split_message_chunks(&leading_nl);
        assert!(leading_chunks.iter().all(|c| !c.trim().is_empty()));
        assert_eq!(leading_chunks.concat(), leading_nl);

        // 4. 无换行的多字节中文与 Emoji 超长单行硬切不碎字符
        let unit = "中🎉"; // 2 个 Unicode 字符（7 个 UTF-8 字节）
        let hard_text = unit.repeat(4500); // 9000 个字符
        let hard_chunks = split_message_chunks(&hard_text);
        assert_eq!(hard_chunks.len(), 3);
        assert_eq!(hard_chunks[0].chars().count(), 4096);
        assert_eq!(hard_chunks[1].chars().count(), 4096);
        assert_eq!(hard_chunks[2].chars().count(), 808);
        assert_eq!(
            hard_chunks.concat(),
            hard_text,
            "硬切拼接后须与原文逐字符一致"
        );
    }

    #[test]
    fn finish_notices_preserve_reply_redact_credentials_and_fall_back_when_empty() {
        let redactor = ImRedactor::new([ImToken::parse("secret-tok-99").unwrap()]);
        for (result, body, notice, expected) in [
            (
                PublicTurnOutcome::Completed,
                "半截回答",
                Some((NoticeLevel::Warn, "模型达到输出上限，回复已截断")),
                "半截回答\n\n［警告：模型达到输出上限，回复已截断］",
            ),
            (
                PublicTurnOutcome::Completed,
                "部分输出",
                Some((
                    NoticeLevel::Warn,
                    "模型以未识别的原因停止（stop-secret-tok-99）",
                )),
                "部分输出\n\n［警告：模型以未识别的原因停止（stop-[REDACTED]）］",
            ),
            (
                PublicTurnOutcome::Completed,
                "",
                Some((NoticeLevel::Warn, "模型回复未完整结束")),
                "［警告：模型回复未完整结束］",
            ),
            (
                PublicTurnOutcome::Completed,
                "正文",
                Some((NoticeLevel::Error, "错误说明\nsecret-tok-99")),
                "正文\n\n［错误：错误说明 [REDACTED]］",
            ),
            (
                PublicTurnOutcome::Completed,
                "",
                Some((NoticeLevel::Error, "错误说明")),
                "［错误：错误说明］",
            ),
            (
                PublicTurnOutcome::Completed,
                "正文",
                Some((NoticeLevel::Info, "补充说明")),
                "正文\n\n［补充说明］",
            ),
            (
                PublicTurnOutcome::Completed,
                "",
                Some((NoticeLevel::Info, "补充说明")),
                "［补充说明］",
            ),
            (
                PublicTurnOutcome::Completed,
                "原正文",
                Some((NoticeLevel::Warn, " \n\t")),
                "原正文",
            ),
            (
                PublicTurnOutcome::Completed,
                "",
                Some((NoticeLevel::Warn, " \n\t")),
                "（本轮已完成，模型未输出文本正文）",
            ),
            (PublicTurnOutcome::Completed, "原正文", None, "原正文"),
            (
                PublicTurnOutcome::Completed,
                "",
                None,
                "（本轮已完成，模型未输出文本正文）",
            ),
            (
                PublicTurnOutcome::Failed,
                "部分正文",
                Some((NoticeLevel::Error, "模型回复已被内容过滤拦截")),
                "部分正文\n\n［本轮执行失败：模型回复已被内容过滤拦截］",
            ),
            (
                PublicTurnOutcome::Failed,
                "部分正文",
                Some((NoticeLevel::Error, "模型已拒绝回答")),
                "部分正文\n\n［本轮执行失败：模型已拒绝回答］",
            ),
            (
                PublicTurnOutcome::Failed,
                "",
                Some((NoticeLevel::Error, "模型未返回任何内容")),
                "［本轮执行失败：模型未返回任何内容］",
            ),
        ] {
            let outcome = InProcessTurnOutcome {
                detail: TurnDetail {
                    turn_id: new_turn_id(),
                    session_id: new_session_id(),
                    start_node: NodeId(2),
                    input_nodes: vec![NodeId(1)],
                    agent_name: AgentName::parse("test").unwrap(),
                    accepted_at: Utc::now(),
                    ended_at: Utc::now(),
                    summary: TurnSummary {
                        outcome: result,
                        notice: notice.map(|(level, text)| Notice {
                            level,
                            text: text.into(),
                        }),
                        progress: StepProgress::Closed {
                            end: lattice_ipc::StepEnd::Finish,
                        },
                    },
                    usage: Box::new(UsageSummary::from_attempts([])),
                    steps: Vec::new(),
                },
                assistant_text: body.into(),
                diagnostic: None,
            };
            let reply = compose_final_reply(&outcome, &redactor);
            assert_eq!(reply[0].plain, expected);
            assert!(!reply[0].plain.contains("secret-tok-99"));
        }
    }

    #[test]
    fn composes_non_completed_outcome_suffix_across_rich_limit_and_redacts() {
        let token = ImToken::parse("secret-tok-77").unwrap();
        let redactor = ImRedactor::new([token]);
        let empty_tok = TokenSummary {
            known: Some(0),
            complete: true,
            overflowed: false,
        };
        let outcome = InProcessTurnOutcome {
            detail: TurnDetail {
                turn_id: new_turn_id(),
                session_id: new_session_id(),
                start_node: NodeId(2),
                input_nodes: vec![NodeId(1)],
                agent_name: AgentName::parse("test").unwrap(),
                accepted_at: Utc::now(),
                ended_at: Utc::now(),
                summary: TurnSummary {
                    outcome: PublicTurnOutcome::Failed,
                    notice: Some(Notice {
                        level: NoticeLevel::Error,
                        text: "上游错误 secret-tok-77".into(),
                    }),
                    progress: StepProgress::Reserved,
                },
                usage: Box::new(UsageSummary {
                    attempts: 0,
                    partial_attempts: 0,
                    kind: UsageCompleteness::Complete,
                    input: empty_tok,
                    cache_read: empty_tok,
                    cache_write: empty_tok,
                    output: empty_tok,
                    reasoning: empty_tok,
                    cost: CostSummary {
                        known: None,
                        unknown_attempts: 0,
                        overflowed: false,
                    },
                }),
                steps: Vec::new(),
            },
            assistant_text: "前序输出".repeat(7500), // 正文正好占满富消息字符预算
            diagnostic: Some(LocalError::new(
                LocalErrorKind::Internal,
                "连接中断 secret-tok-77",
            )),
        };

        let composed = compose_final_reply(&outcome, &redactor);
        assert_eq!(composed.len(), 2, "结局尾注超过正文预算时应单独成片");
        assert_eq!(composed[0].plain, "前序输出".repeat(7500));
        assert_eq!(
            composed[1].html,
            "<p>［本轮执行失败：连接中断 [REDACTED]］</p>"
        );
        assert!(composed.iter().all(|c| c.char_count() <= 30000));
    }

    #[test]
    fn compose_final_reply_formats_image_and_size_rejections_from_live_diagnostic_and_recovered_notice()
     {
        let token = ImToken::parse("secret-tok-415").unwrap();
        let redactor = ImRedactor::new([token]);
        let empty_tok = TokenSummary {
            known: Some(0),
            complete: true,
            overflowed: false,
        };
        let make_outcome =
            |pub_outcome: PublicTurnOutcome,
             assistant_text: &str,
             diag_msg: Option<&str>,
             notice_msg: Option<&str>| InProcessTurnOutcome {
                detail: TurnDetail {
                    turn_id: new_turn_id(),
                    session_id: new_session_id(),
                    start_node: NodeId(2),
                    input_nodes: vec![NodeId(1)],
                    agent_name: AgentName::parse("test").unwrap(),
                    accepted_at: Utc::now(),
                    ended_at: Utc::now(),
                    summary: TurnSummary {
                        outcome: pub_outcome,
                        notice: notice_msg.map(|text| Notice {
                            level: NoticeLevel::Error,
                            text: text.to_owned(),
                        }),
                        progress: StepProgress::Reserved,
                    },
                    usage: Box::new(UsageSummary {
                        attempts: 0,
                        partial_attempts: 0,
                        kind: UsageCompleteness::Complete,
                        input: empty_tok,
                        cache_read: empty_tok,
                        cache_write: empty_tok,
                        output: empty_tok,
                        reasoning: empty_tok,
                        cost: CostSummary {
                            known: None,
                            unknown_attempts: 0,
                            overflowed: false,
                        },
                    }),
                    steps: Vec::new(),
                },
                assistant_text: assistant_text.to_owned(),
                diagnostic: diag_msg.map(|msg| LocalError::new(LocalErrorKind::BadRequest, msg)),
            };

        let cases = [
            (
                "不支持图片输入",
                "模型 local/m-secret-tok-415 不支持图片输入；请改用支持图片的模型，或执行 lattice session context-op 移出/替换历史图片，或执行 lattice session rewind 退回不含图片的节点",
                "不支持图片输入",
            ),
            (
                "32 MiB 本地请求体预算",
                "编码后的模型请求超过 LATTICE 本地请求体预算（32 MiB），请减少图片，或执行 lattice session context-op 精简历史内容与图片、lattice session rewind 退回较早节点或新建会话",
                "本地请求体预算（32 MiB）",
            ),
            (
                "远端 HTTP 413",
                "HTTP 413 request_too_large: secret-tok-415 exceeds limit；目标服务拒绝了本次请求大小（HTTP 413），请减少图片，或执行 lattice session context-op 精简历史内容与图片、lattice session rewind 退回较早节点或新建会话",
                "目标服务拒绝了本次请求大小（HTTP 413）",
            ),
        ];

        for (label, raw_msg, expected_reason) in cases {
            // 1. 实时路径：outcome.diagnostic 存在
            let live = compose_final_reply(
                &make_outcome(PublicTurnOutcome::Failed, "", Some(raw_msg), None),
                &redactor,
            );
            // 2. 重挂/重启恢复路径：outcome.diagnostic == None，从持久 summary.notice.text 恢复
            let recovered = compose_final_reply(
                &make_outcome(PublicTurnOutcome::Failed, "", None, Some(raw_msg)),
                &redactor,
            );
            assert_eq!(
                live, recovered,
                "{label} 在实时 diagnostic 与持久 summary.notice 恢复路径下的输出必须一致"
            );
            for rendered in [&live[0].plain, &recovered[0].plain] {
                assert!(
                    !rendered.contains("secret-tok-415"),
                    "{label} 不得泄露机器人凭据：{rendered}"
                );
                assert!(
                    rendered.starts_with("［本轮执行失败：") && rendered.ends_with('］'),
                    "{label} 应保持失败结局说明格式：{rendered}"
                );
                assert!(
                    rendered.contains(expected_reason)
                        && rendered.contains("减少图片")
                        && rendered.contains("/new")
                        && rendered.contains("lattice session context-op")
                        && rendered.contains("lattice session rewind"),
                    "{label} 应包含脱敏中文原因与完整 IM 引导：{rendered}"
                );
                assert_eq!(
                    rendered.matches("减少图片").count(),
                    1,
                    "{label} 不得重复拼接引导文案：{rendered}"
                );
            }
        }

        // 反例与超长模型名核验：HTTP 404 含 "model HTTP 413 not found" 绝不附加大小拒绝引导，600 字符长模型名在截断前识别
        let not_found_413 = compose_final_reply(
            &make_outcome(
                PublicTurnOutcome::Failed,
                "",
                Some("HTTP 404 not_found_error: model HTTP 413 not found"),
                None,
            ),
            &redactor,
        );
        assert_eq!(
            not_found_413[0].plain,
            "［本轮执行失败：HTTP 404 not_found_error: model HTTP 413 not found］",
            "HTTP 404 正文含 HTTP 413 字样时不得误触发请求大小拒绝引导"
        );
        assert!(
            !not_found_413[0]
                .plain
                .contains("目标服务拒绝了本次请求大小")
        );
        assert!(!not_found_413[0].plain.contains("/new"));

        let long_model_raw = format!(
            "模型 local/{} 不支持图片输入；请改用支持图片的模型，或执行 lattice session context-op 移出/替换历史图片，或执行 lattice session rewind 退回不含图片的节点",
            "a".repeat(600)
        );
        let long_model_reply = compose_final_reply(
            &make_outcome(PublicTurnOutcome::Failed, "", None, Some(&long_model_raw)),
            &redactor,
        );
        assert!(
            long_model_reply[0].plain.contains("不支持图片输入")
                && long_model_reply[0].plain.contains("减少图片")
                && long_model_reply[0].plain.contains("/new")
                && long_model_reply[0]
                    .plain
                    .contains("lattice session context-op")
                && long_model_reply[0].plain.contains("lattice session rewind"),
            "Failed 结局下超长模型名必须在截断前识别并保留完整引导：{}",
            long_model_reply[0].plain
        );

        // 普通 Failed、Cancelled 与 Completed 保持不变
        assert_eq!(
            compose_final_reply(
                &make_outcome(
                    PublicTurnOutcome::Failed,
                    "",
                    None,
                    Some("HTTP 502 Bad Gateway"),
                ),
                &redactor,
            )[0]
            .plain,
            "［本轮执行失败：HTTP 502 Bad Gateway］"
        );
        assert_eq!(
            compose_final_reply(
                &make_outcome(
                    PublicTurnOutcome::Cancelled,
                    "半截输出",
                    None,
                    Some("用户取消"),
                ),
                &redactor,
            )[0]
            .plain,
            "半截输出\n\n［本轮已取消：用户取消］"
        );
        assert_eq!(
            compose_final_reply(
                &make_outcome(PublicTurnOutcome::Completed, "正常回复", None, None),
                &redactor,
            )[0]
            .plain,
            "正常回复"
        );
    }

    #[test]
    fn active_drafts_allocates_positive_random_ids_across_instances() {
        let chat = ChatKey::from_platform_id("tg", "1001");
        let inst_a = Arc::new(ActiveDrafts::default());
        let inst_b = Arc::new(ActiveDrafts::default());

        let lease_a = inst_a.register(chat.clone(), new_turn_id());
        let lease_b = inst_b.register(chat.clone(), new_turn_id());
        assert!(lease_a.draft_id() > 0 && lease_a.draft_id() <= i64::from(i32::MAX));
        assert!(lease_b.draft_id() > 0 && lease_b.draft_id() <= i64::from(i32::MAX));
        assert_ne!(
            lease_a.draft_id(),
            lease_b.draft_id(),
            "跨实例草稿编号应由随机源独立分配，避免重挂后从固定起点复用"
        );
        assert_eq!(
            inst_b.lookup(&chat, lease_a.draft_id()),
            None,
            "新实例不得将旧实例的 draft_id 误认为本实例轮次"
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SentKind {
        Plain,
        RichHtml,
    }

    impl RecordingDraftIo {
        async fn record_send_message(
            &self,
            _chat: &ChatKey,
            text: &str,
            kind: SentKind,
        ) -> Result<(), TelegramApiError> {
            self.send_attempts.lock().unwrap().push((
                tokio::time::Instant::now(),
                text.to_owned(),
                kind,
            ));
            if let Some(next) = self.send_outcomes.lock().unwrap().pop_front() {
                next?;
            }
            self.sent_messages
                .lock()
                .unwrap()
                .push((text.to_owned(), kind));
            Ok(())
        }

        async fn record_send_message_draft(
            &self,
            chat: &ChatKey,
            draft_id: i64,
            text: &str,
            kind: SentKind,
            can_stop: bool,
        ) -> Result<(), TelegramApiError> {
            self.drafts.lock().unwrap().push((
                tokio::time::Instant::now(),
                chat.clone(),
                draft_id,
                text.to_owned(),
                kind,
                can_stop,
            ));
            Ok(())
        }
    }

    type RecordedDraft = (tokio::time::Instant, ChatKey, i64, String, SentKind, bool);
    type RecordedSendAttempt = (tokio::time::Instant, String, SentKind);
    type RecordedChatAction = (tokio::time::Instant, ChatKey, TelegramChatAction);
    type ScriptedChatAction = (Duration, Result<(), TelegramApiError>);

    #[derive(Default)]
    struct RecordingDraftIo {
        drafts: StdMutex<Vec<RecordedDraft>>,
        chat_actions: StdMutex<Vec<RecordedChatAction>>,
        chat_action_outcomes: StdMutex<VecDeque<ScriptedChatAction>>,
        chat_action_gate: StdMutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                tokio::sync::oneshot::Receiver<()>,
            )>,
        >,
        send_outcomes: StdMutex<VecDeque<Result<(), TelegramApiError>>>,
        send_attempts: StdMutex<Vec<RecordedSendAttempt>>,
        sent_messages: StdMutex<Vec<(String, SentKind)>>,
    }

    #[async_trait::async_trait]
    impl TelegramIo for RecordingDraftIo {
        async fn get_updates(
            &self,
            _timeout_secs: u32,
        ) -> Result<TelegramPollBatch, TelegramApiError> {
            Ok(TelegramPollBatch::default())
        }

        async fn set_my_commands(
            &self,
            _commands: &[crate::telegram::TelegramBotCommand],
            _scope: crate::telegram::TelegramBotCommandScope,
        ) -> Result<(), TelegramApiError> {
            Ok(())
        }

        fn acknowledge(&self, _inbound_ids: &[crate::identity::InboundId]) {}

        async fn send_message(&self, chat: &ChatKey, text: &str) -> Result<(), TelegramApiError> {
            self.record_send_message(chat, text, SentKind::Plain).await
        }

        async fn send_rich_message(
            &self,
            chat: &ChatKey,
            text: &str,
        ) -> Result<(), TelegramApiError> {
            self.record_send_message(chat, text, SentKind::RichHtml)
                .await
        }

        async fn send_chat_action(
            &self,
            chat: &ChatKey,
            action: TelegramChatAction,
        ) -> Result<(), TelegramApiError> {
            self.chat_actions.lock().unwrap().push((
                tokio::time::Instant::now(),
                chat.clone(),
                action,
            ));
            let gate = self.chat_action_gate.lock().unwrap().take();
            if let Some((entered_tx, release_rx)) = gate {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
            }
            let scripted = self.chat_action_outcomes.lock().unwrap().pop_front();
            if let Some((delay, res)) = scripted {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                res?;
            }
            Ok(())
        }

        async fn send_message_draft(
            &self,
            chat: &ChatKey,
            draft_id: i64,
            text: &str,
            can_stop: bool,
        ) -> Result<(), TelegramApiError> {
            self.record_send_message_draft(chat, draft_id, text, SentKind::Plain, can_stop)
                .await
        }

        async fn send_rich_message_draft(
            &self,
            chat: &ChatKey,
            draft_id: i64,
            text: &str,
            can_stop: bool,
        ) -> Result<(), TelegramApiError> {
            self.record_send_message_draft(chat, draft_id, text, SentKind::RichHtml, can_stop)
                .await
        }

        async fn download_file(
            &self,
            _file_id: &str,
            _max_bytes: usize,
        ) -> Result<Vec<u8>, crate::telegram::TelegramDownloadError> {
            Err(crate::telegram::TelegramDownloadError::Api(
                TelegramApiError::Retryable {
                    diagnostic: "草稿节流单测替身未配置文件下载".into(),
                },
            ))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn draft_pacer_throttles_to_1s_coalesces_keeps_alive_at_15s_and_truncates_tail() {
        let start = tokio::time::Instant::now();
        let io = Arc::new(RecordingDraftIo::default());
        let throttles = Arc::new(ChatDraftThrottleMap::default());
        let chat = ChatKey::from_platform_id("tg", "888");
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (_stop_tx, mut stop_rx) = watch::channel(false);

        let io_clone = Arc::clone(&io);
        let throttles_clone = Arc::clone(&throttles);
        let chat_clone = chat.clone();
        let driver = tokio::spawn(async move {
            let mut pacer = DraftPacer::new(&chat_clone, 42, &throttles_clone);
            loop {
                loop {
                    match rx.try_recv() {
                        Ok(text) => pacer.record_snapshot(text),
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => return,
                    }
                }
                let Some(deadline) = pacer.next_deadline().await else {
                    tokio::select! {
                        _ = wait_stop_signal(&mut stop_rx) => return,
                        next = rx.recv() => match next {
                            Some(text) => pacer.record_snapshot(text),
                            None => return,
                        },
                    }
                    continue;
                };
                if tokio::time::Instant::now() < deadline {
                    tokio::select! {
                        _ = wait_stop_signal(&mut stop_rx) => return,
                        next = rx.recv() => match next {
                            Some(text) => pacer.record_snapshot(text),
                            None => return,
                        },
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                    continue;
                }
                let Some((preview, started_at)) = pacer.prepare_send().await else {
                    continue;
                };
                let mut send_fut = std::pin::pin!(preview.send(io_clone.as_ref(), &chat_clone, 42));
                let send_res = loop {
                    tokio::select! {
                        biased;
                        _ = wait_stop_signal(&mut stop_rx) => return,
                        next = rx.recv() => match next {
                            Some(text) => pacer.record_snapshot(text),
                            None => return,
                        },
                        res = &mut send_fut => break res,
                    }
                };
                pacer
                    .finish_send(started_at, preview.was_rich(), send_res)
                    .await;
            }
        });

        // t=0：第一份快照立即发出
        tx.send("首段".into()).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(io.drafts.lock().unwrap().len(), 1);
        assert_eq!(io.drafts.lock().unwrap()[0].3, "<p>首段</p>");
        assert!(io.drafts.lock().unwrap()[0].5, "草稿必须附带 can_stop=true");

        // 1 秒节流窗口内连续产生多份快照（最后一份超过富消息预算），应合并并在 t=1s 只发末尾完整块
        tokio::time::advance(Duration::from_millis(200)).await;
        tx.send("中间态一".into()).unwrap();
        tokio::time::advance(Duration::from_millis(300)).await;
        let long_draft = format!("{}\n\n尾部正文", "头".repeat(30000));
        tx.send(long_draft).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            io.drafts.lock().unwrap().len(),
            1,
            "未满 1 秒节流间隔前不得提前推送"
        );

        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        {
            let recorded = io.drafts.lock().unwrap();
            assert_eq!(recorded.len(), 2, "满 1 秒后应发出合并后的最新草稿");
            assert_eq!(recorded[1].0.duration_since(start), Duration::from_secs(1));
            assert_eq!(recorded[1].3, "<p>尾部正文</p>");
        }

        // 正文不再变化，推进 14 秒仍不重发，满 15 秒（即 t=16s）触发保活刷新
        tokio::time::advance(Duration::from_secs(14)).await;
        tokio::task::yield_now().await;
        assert_eq!(io.drafts.lock().unwrap().len(), 2);

        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        {
            let recorded = io.drafts.lock().unwrap();
            assert_eq!(
                recorded.len(),
                3,
                "无新增量的在途轮次应在 15 秒时保活刷新草稿"
            );
            assert_eq!(recorded[2].0.duration_since(start), Duration::from_secs(16));
        }

        // 模型重试或步骤切换发出空快照 "" 时，必须发送思考块草稿清除先前残留正文，随后新尝试正文正常发出
        tokio::time::advance(Duration::from_secs(1)).await;
        tx.send(String::new()).unwrap();
        tokio::task::yield_now().await;
        {
            let recorded = io.drafts.lock().unwrap();
            assert_eq!(
                recorded.len(),
                4,
                "重试产生空快照时必须向 Telegram 发送思考块草稿"
            );
            assert_eq!(recorded[3].3, "<tg-thinking>思考中…</tg-thinking>");
            assert!(recorded[3].5);
        }

        tokio::time::advance(Duration::from_secs(1)).await;
        tx.send("重试后新正文".into()).unwrap();
        tokio::task::yield_now().await;
        {
            let recorded = io.drafts.lock().unwrap();
            assert_eq!(recorded.len(), 5);
            assert_eq!(recorded[4].3, "<p>重试后新正文</p>");
        }

        drop(tx);
        driver.await.expect("草稿驱动任务应正常收尾");
    }

    #[tokio::test(start_paused = true)]
    async fn send_text_reliably_honors_unclamped_429_retry_after_and_treats_403_as_terminal() {
        let start = tokio::time::Instant::now();
        let io = RecordingDraftIo::default();
        let chat = ChatKey::from_platform_id("tg", "999");
        let (_stop_tx, stop_rx) = watch::channel(false);

        {
            let mut outcomes = io.send_outcomes.lock().unwrap();
            // 服务端要求 120 秒（超过本地 30 秒退避上限），必须完整等待 120 秒后才重试
            outcomes.push_back(Err(TelegramApiError::RateLimited {
                retry_after: Some(Duration::from_secs(120)),
                diagnostic: "429".into(),
            }));
            outcomes.push_back(Err(TelegramApiError::Retryable {
                diagnostic: "502".into(),
            }));
            outcomes.push_back(Ok(()));
        }

        let res = send_text_reliably(&io, &chat, "重试后成功", stop_rx.clone())
            .await
            .expect("不应被停止打断");
        assert_eq!(res, SendDisposition::Delivered);
        assert_eq!(
            io.sent_messages
                .lock()
                .unwrap()
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["重试后成功"]
        );
        {
            let attempts = io.send_attempts.lock().unwrap();
            assert_eq!(attempts.len(), 3);
            assert_eq!(attempts[0].0.duration_since(start), Duration::ZERO);
            assert_eq!(
                attempts[1].0.duration_since(start),
                Duration::from_secs(120),
                "HTTP 429 指定 retry_after=120s 时不得被本地 30s 上限截断"
            );
            assert_eq!(
                attempts[2].0.duration_since(start),
                Duration::from_secs(120) + INITIAL_SEND_BACKOFF * 2,
                "后续无 retry_after 的 502 错误使用受限本地退避"
            );
        }

        // 403 拒收：不重试，直接返回 PlatformRejected
        {
            let mut outcomes = io.send_outcomes.lock().unwrap();
            outcomes.push_back(Err(TelegramApiError::Rejected {
                status: 403,
                diagnostic: "用户已屏蔽机器人".into(),
            }));
            outcomes.push_back(Ok(()));
        }
        let rejected = send_text_reliably(&io, &chat, "被拒消息", stop_rx.clone())
            .await
            .expect("不应被停止打断");
        assert_eq!(rejected, SendDisposition::PlatformRejected);
        assert_eq!(
            io.sent_messages.lock().unwrap().len(),
            1,
            "403 平台拒收后不得继续重试发送"
        );

        // 超大 retry_after（u64::MAX 秒，溢出 Instant 表示范围）：send_text_reliably 与 DraftPacer 均不 panic 且正常响应停机
        let (overflow_stop_tx, overflow_stop_rx) = watch::channel(false);
        {
            let mut outcomes = io.send_outcomes.lock().unwrap();
            outcomes.clear();
            outcomes.push_back(Err(TelegramApiError::RateLimited {
                retry_after: Some(Duration::from_secs(u64::MAX)),
                diagnostic: "429 overflow".into(),
            }));
        }
        let throttles = ChatDraftThrottleMap::default();
        let mut pacer = DraftPacer::new(&chat, 7, &throttles);
        pacer.record_snapshot("首段草稿".into());
        let (_, started_at) = pacer.prepare_send().await.expect("首次草稿应允许准备发送");
        pacer
            .finish_send(
                started_at,
                false,
                Err(TelegramApiError::RateLimited {
                    retry_after: Some(Duration::from_secs(u64::MAX)),
                    diagnostic: "429 draft overflow".into(),
                }),
            )
            .await;
        pacer.record_snapshot("溢出退避后的草稿更新".into());
        assert_eq!(
            pacer.next_deadline().await,
            None,
            "草稿 retry_after 溢出 Instant 时应进入无限期退避，不得退化为立即重发"
        );
        assert!(pacer.prepare_send().await.is_none());

        let send_task = tokio::spawn(async move {
            send_text_reliably(&io, &chat, "等待停机", overflow_stop_rx).await
        });
        tokio::task::yield_now().await;
        assert!(
            !send_task.is_finished(),
            "溢出 Instant 的 retry_after 在停机前应持续挂起等待停机信号"
        );
        overflow_stop_tx.send(true).unwrap();
        assert_eq!(
            send_task.await.expect("send_text_reliably 不得 panic"),
            Err(SendInterrupted)
        );
    }

    #[test]
    fn stopped_partials_use_only_last_step_last_nonempty_attempt_and_preserve_notes() {
        let redactor = ImRedactor::new([ImToken::parse("secret-tok-partial").unwrap()]);
        let id = new_turn_id();
        let step = |ordinal, partials: Vec<Option<&str>>| -> lattice_ipc::StepDetail {
            serde_json::from_value(serde_json::json!({
                "node":ordinal + 2,"key":{"turn_id":id,"ordinal":ordinal},
                "progress":{"progress":"closed","end":{"end":"stop","cause":{"cause":"cancelled"}}},
                "end":{"end":"stop","cause":{"cause":"cancelled"}},"slots":[],"updated_at":"2026-10-17T00:00:01Z",
                "attempts":partials.into_iter().enumerate().map(|(n, partial)| serde_json::json!({
                    "attempt":n,"origin":{"protocol":"chat-completions","provider_id":"openai"},
                    "usage":null,"usage_kind":"partial","cost":null,"retry_delay_ms":null,
                    "progress":{"progress":"ended","end":{"end":"stopped","cause":{"cause":"cancelled"},"partial_text":partial},"diagnostic":null},
                    "end":{"end":"stopped","cause":{"cause":"cancelled"},"diagnostic":null,"partial_text":partial}
                })).collect::<Vec<_>>()
            })).unwrap()
        };
        for result in [PublicTurnOutcome::Cancelled, PublicTurnOutcome::Failed] {
            let mut outcome = InProcessTurnOutcome {
                detail: TurnDetail {
                    turn_id: id,
                    session_id: new_session_id(),
                    start_node: NodeId(2),
                    input_nodes: vec![NodeId(1)],
                    agent_name: AgentName::parse("test").unwrap(),
                    accepted_at: Utc::now(),
                    ended_at: Utc::now(),
                    summary: TurnSummary {
                        outcome: result.clone(),
                        notice: Some(Notice {
                            level: NoticeLevel::Error,
                            text: "原因 secret-tok-partial".into(),
                        }),
                        progress: StepProgress::Reserved,
                    },
                    usage: Box::new(UsageSummary::from_attempts([])),
                    steps: vec![],
                },
                assistant_text: String::new(),
                diagnostic: None,
            };
            let note = if result == PublicTurnOutcome::Cancelled {
                "［本轮已取消：原因 [REDACTED]］"
            } else {
                "［本轮执行失败：原因 [REDACTED]］"
            };
            for (partials, expected) in [
                (vec![Some("残片1")], "残片1"),
                (vec![Some("残片1"), None], "残片1"),
                (vec![Some("残片1"), Some("残片2")], "残片2"),
            ] {
                outcome.detail.steps = vec![step(0, partials)];
                assert_eq!(
                    compose_final_reply(&outcome, &redactor)[0].plain,
                    format!("{expected}\n\n［回复已中断，内容不完整］\n{note}")
                );
            }
            outcome.detail.steps.push(step(1, vec![None]));
            assert_eq!(
                compose_final_reply(&outcome, &redactor)[0].plain,
                note,
                "不得取前步正文"
            );
            outcome.detail.steps[1] = step(1, vec![Some("**正文** <tag>")]);
            let rich = compose_final_reply(&outcome, &redactor);
            assert_eq!(
                rich[0].html,
                format!(
                    "<p><b>正文</b> &lt;tag&gt;</p><p>［回复已中断，内容不完整］<br>{note}</p>"
                )
            );
            let long = "甲".repeat(crate::markdown::MAX_RICH_MESSAGE_CHARS);
            outcome.detail.steps[1] = step(1, vec![Some(&long)]);
            for diagnostic in [
                None,
                Some(LocalError::new(
                    LocalErrorKind::Internal,
                    "原因 secret-tok-partial",
                )),
            ] {
                outcome.diagnostic = diagnostic;
                let reply = compose_final_reply(&outcome, &redactor);
                assert_eq!(reply.len(), 2);
                assert_eq!(reply[0].plain, long);
                assert_eq!(
                    reply[1].plain,
                    format!("［回复已中断，内容不完整］\n{note}")
                );
                assert!(!reply[1].html.contains("secret-tok-partial"));
            }
            outcome.assistant_text = "完整回复".into();
            assert_eq!(
                compose_final_reply(&outcome, &redactor)[0].plain,
                format!("完整回复\n\n{note}")
            );
            outcome.detail.summary.outcome = PublicTurnOutcome::Completed;
            outcome.detail.summary.notice = None;
            assert_eq!(
                compose_final_reply(&outcome, &redactor)[0].plain,
                "完整回复"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn draft_pacer_emits_initial_thinking_draft_and_keeps_alive_before_first_text() {
        let start = tokio::time::Instant::now();
        let throttles = ChatDraftThrottleMap::default();
        let chat = ChatKey::from_platform_id("tg", "701");
        let mut pacer = DraftPacer::new(&chat, 9, &throttles);

        // 未收到任何文本快照时，t=0 立即准备发送思考块草稿 ""
        assert_eq!(pacer.next_deadline().await, Some(start));
        let (preview0, started0) = pacer.prepare_send().await.expect("应立即发送思考块草稿");
        assert_eq!(
            preview0.payload,
            DraftPayload::Rich("<tg-thinking>思考中…</tg-thinking>".into())
        );
        assert!(!preview0.has_assistant_text);
        assert_eq!(started0, start);
        pacer.finish_send(started0, true, Ok(())).await;

        // 仍无正文时，满保活间隔后保活思考块草稿
        assert_eq!(
            pacer.next_deadline().await,
            Some(start + DRAFT_KEEPALIVE_INTERVAL)
        );
        tokio::time::advance(DRAFT_KEEPALIVE_INTERVAL).await;
        let (preview1, started1) = pacer
            .prepare_send()
            .await
            .expect("满保活间隔应保活思考块草稿");
        assert_eq!(
            preview1.payload,
            DraftPayload::Rich("<tg-thinking>思考中…</tg-thinking>".into())
        );
        assert!(!preview1.has_assistant_text);
        pacer.finish_send(started1, true, Ok(())).await;

        // 200ms 后首字到达，受 1 秒节流约束，在上一次保活后满 1 秒发出
        tokio::time::advance(Duration::from_millis(200)).await;
        pacer.record_snapshot("首字正文".into());
        assert_eq!(
            pacer.next_deadline().await,
            Some(started1 + DRAFT_THROTTLE_INTERVAL)
        );
        assert!(pacer.prepare_send().await.is_none());

        tokio::time::advance(Duration::from_millis(800)).await;
        let (preview2, started2) = pacer.prepare_send().await.expect("满 1 秒应发出首字正文");
        assert_eq!(
            preview2.payload,
            DraftPayload::Rich("<p>首字正文</p>".into())
        );
        assert!(preview2.has_assistant_text);
        pacer.finish_send(started2, true, Ok(())).await;

        // 超过 1 秒后再次收到新正文，立即发出
        tokio::time::advance(Duration::from_secs(2)).await;
        pacer.record_snapshot("后续正文".into());
        let now = tokio::time::Instant::now();
        assert_eq!(pacer.next_deadline().await, Some(now));
        let (preview3, _) = pacer.prepare_send().await.expect("节流窗口外应立即发送");
        assert_eq!(
            preview3.payload,
            DraftPayload::Rich("<p>后续正文</p>".into())
        );
        assert!(preview3.has_assistant_text);
    }

    #[test]
    fn compose_final_reply_renders_markdown_body_while_keeping_outcome_notice_plain() {
        let redactor = ImRedactor::new([ImToken::parse("secret-tok-md").unwrap()]);
        let outcome = InProcessTurnOutcome {
            detail: TurnDetail {
                turn_id: new_turn_id(),
                session_id: new_session_id(),
                start_node: NodeId(2),
                input_nodes: vec![NodeId(1)],
                agent_name: AgentName::parse("test").unwrap(),
                accepted_at: Utc::now(),
                ended_at: Utc::now(),
                summary: TurnSummary {
                    outcome: PublicTurnOutcome::Completed,
                    notice: Some(Notice {
                        level: NoticeLevel::Warn,
                        text: "包含 **星号** <tg-button>伪造</tg-button> 与 secret-tok-md".into(),
                    }),
                    progress: StepProgress::Closed {
                        end: lattice_ipc::StepEnd::Finish,
                    },
                },
                usage: Box::new(UsageSummary::from_attempts([])),
                steps: Vec::new(),
            },
            assistant_text: "**正文** 与 `code`".into(),
            diagnostic: None,
        };

        let composed = compose_final_reply(&outcome, &redactor);
        assert_eq!(
            composed[0].plain,
            "正文 与 code\n\n［警告：包含 **星号** <tg-button>伪造</tg-button> 与 [REDACTED]］"
        );
        assert_eq!(
            composed[0].html,
            "<p><b>正文</b> 与 <code>code</code></p><p>［警告：包含 **星号** &lt;tg-button&gt;伪造&lt;/tg-button&gt; 与 [REDACTED]］</p>"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rich_400_falls_back_only_for_that_chunk_and_403_is_terminal() {
        let io = RecordingDraftIo::default();
        let chat = ChatKey::from_platform_id("tg", "704");
        let (_stop_tx, stop_rx) = watch::channel(false);
        let chunks = pack_rich_chunks(render_markdown_blocks(&format!(
            "**{}**\n\n**{}**\n\n**末片**",
            "甲".repeat(30000),
            "乙".repeat(30000)
        )));
        io.send_outcomes.lock().unwrap().extend([
            Ok(()),
            Err(TelegramApiError::Rejected {
                status: 400,
                diagnostic: "富消息被拒".into(),
            }),
        ]);
        assert_eq!(
            send_rich_reliably(&io, &chat, &chunks, stop_rx.clone())
                .await
                .unwrap(),
            SendDisposition::Delivered
        );
        {
            let attempts = io.send_attempts.lock().unwrap();
            assert_eq!(attempts.len(), 11);
            assert_eq!(
                attempts[0].1,
                format!("<p><b>{}</b></p>", "甲".repeat(30000))
            );
            assert_eq!(attempts[1].2, SentKind::RichHtml);
            for attempt in &attempts[2..10] {
                assert_eq!(attempt.2, SentKind::Plain);
                assert!(attempt.1.chars().count() <= 4096);
            }
            assert_eq!(
                attempts[2..10]
                    .iter()
                    .map(|a| a.1.as_str())
                    .collect::<String>(),
                "乙".repeat(30000)
            );
            assert_eq!(attempts[10].1, "<p><b>末片</b></p>");
            assert_eq!(attempts[10].2, SentKind::RichHtml);
        }
        let short = render_markdown_blocks("**测试**");
        for statuses in [vec![400, 400], vec![403]] {
            io.send_attempts.lock().unwrap().clear();
            io.send_outcomes
                .lock()
                .unwrap()
                .extend(statuses.iter().map(|status| {
                    Err(TelegramApiError::Rejected {
                        status: *status,
                        diagnostic: "平台拒收".into(),
                    })
                }));
            assert_eq!(
                send_rich_reliably(&io, &chat, &short, stop_rx.clone())
                    .await
                    .unwrap(),
                SendDisposition::PlatformRejected
            );
            assert_eq!(io.send_attempts.lock().unwrap().len(), statuses.len());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rich_draft_rejection_switches_this_turn_to_plain_character_tail() {
        let chat = ChatKey::from_platform_id("tg", "705");
        let throttles = ChatDraftThrottleMap::default();
        let mut pacer = DraftPacer::new(&chat, 55, &throttles);
        let (thinking, started) = pacer.prepare_send().await.unwrap();
        assert!(!thinking.has_assistant_text);
        pacer
            .finish_send(
                started,
                true,
                Err(TelegramApiError::Rejected {
                    status: 400,
                    diagnostic: "富草稿被拒".into(),
                }),
            )
            .await;
        tokio::time::advance(DRAFT_THROTTLE_INTERVAL).await;
        let (empty, started) = pacer.prepare_send().await.unwrap();
        assert_eq!(empty.payload, DraftPayload::Plain(String::new()));
        assert!(!empty.has_assistant_text);
        pacer.finish_send(started, false, Ok(())).await;
        pacer.record_snapshot(format!("**头部{}", "🎉".repeat(4096)));
        tokio::time::advance(DRAFT_THROTTLE_INTERVAL).await;
        let (tail, _) = pacer.prepare_send().await.unwrap();
        assert_eq!(tail.payload, DraftPayload::Plain("🎉".repeat(4096)));
        assert!(tail.has_assistant_text);
    }

    #[tokio::test(start_paused = true)]
    async fn typing_loop_refreshes_throttles_backs_off_stops_on_non_retryable_and_cancels_inflight()
    {
        let start = tokio::time::Instant::now();
        let io = Arc::new(RecordingDraftIo::default());
        let throttles = Arc::new(ChatTypingThrottleMap::default());
        let chat = ChatKey::from_platform_id("tg", "702");
        let (_stop_tx, stop_rx) = watch::channel(false);

        // 1. 正常每 4 秒刷新，同对话并发第二个 typing 任务共享节流不重复发包
        let (lease_a, cancel_a) = TypingLease::new();
        let (lease_b, cancel_b) = TypingLease::new();
        let task_a = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_a, stop).await;
            })
        };
        let task_b = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_b, stop).await;
            })
        };

        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        drop(lease_a);
        drop(lease_b);
        task_a.await.unwrap();
        task_b.await.unwrap();

        {
            let recorded = io.chat_actions.lock().unwrap();
            let offsets: Vec<Duration> = recorded
                .iter()
                .map(|(ts, c, a)| {
                    assert_eq!(c, &chat);
                    assert_eq!(*a, TelegramChatAction::Typing);
                    ts.duration_since(start)
                })
                .collect();
            assert_eq!(
                offsets,
                vec![
                    Duration::ZERO,
                    Duration::from_secs(4),
                    Duration::from_secs(8)
                ],
                "并发 typing 任务应共享 4 秒软冷却，在 0s/4s/8s 各发一次"
            );
        }

        // 2. clear_soft_cooldown 允许 sendMessage 后下一轮立即发 typing（此时 t=8s，软冷却原本到 t=12s）
        throttles.clear_soft_cooldown(&chat).await;
        io.chat_actions.lock().unwrap().clear();

        // 3. 慢成功请求（耗时 6 秒 > 4 秒）返回后至少间隔 MIN_TYPING_GAP(1s) 再发下一次，不紧循环
        io.chat_action_outcomes
            .lock()
            .unwrap()
            .push_back((Duration::from_secs(6), Ok(())));
        let (lease_slow, cancel_slow) = TypingLease::new();
        let slow_start = tokio::time::Instant::now();
        let task_slow = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_slow, stop).await;
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(io.chat_actions.lock().unwrap().len(), 1);
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            io.chat_actions.lock().unwrap().len(),
            1,
            "慢成功请求返回后未满 1 秒最小间隔前不得紧循环重发"
        );
        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        assert_eq!(io.chat_actions.lock().unwrap().len(), 2);
        assert_eq!(
            io.chat_actions.lock().unwrap()[1]
                .0
                .duration_since(slow_start),
            Duration::from_secs(7)
        );
        drop(lease_slow);
        task_slow.await.unwrap();

        // 4. 5xx 指数退避（4s -> 8s）与 429 retry_after（不被 clear_soft_cooldown 清除）
        throttles.clear_soft_cooldown(&chat).await;
        io.chat_actions.lock().unwrap().clear();
        {
            let mut outcomes = io.chat_action_outcomes.lock().unwrap();
            outcomes.push_back((
                Duration::ZERO,
                Err(TelegramApiError::Retryable {
                    diagnostic: "502".into(),
                }),
            ));
            outcomes.push_back((
                Duration::ZERO,
                Err(TelegramApiError::RateLimited {
                    retry_after: Some(Duration::from_secs(20)),
                    diagnostic: "429".into(),
                }),
            ));
        }
        let err_start = tokio::time::Instant::now();
        let (lease_err, cancel_err) = TypingLease::new();
        let task_err = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_err, stop).await;
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(io.chat_actions.lock().unwrap().len(), 1);
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(io.chat_actions.lock().unwrap().len(), 2);
        drop(lease_err);
        task_err.await.unwrap();

        // 清除软冷却后启动新轮次，仍须遵守 429 的 20 秒限流截止（err_start + 4s + 20s = err_start + 24s）
        throttles.clear_soft_cooldown(&chat).await;
        let (lease_after_429, cancel_after_429) = TypingLease::new();
        let task_after_429 = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_after_429, stop).await;
            })
        };
        tokio::time::advance(Duration::from_secs(19)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            io.chat_actions.lock().unwrap().len(),
            2,
            "clear_soft_cooldown 不得清除未到期的 429 retry_after 限流"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(io.chat_actions.lock().unwrap().len(), 3);
        assert_eq!(
            io.chat_actions.lock().unwrap()[2]
                .0
                .duration_since(err_start),
            Duration::from_secs(24)
        );
        drop(lease_after_429);
        task_after_429.await.unwrap();

        // 5. 不可重试错误（400/401/403/404）立即结束循环不再重试
        for err in [
            TelegramApiError::Rejected {
                status: 400,
                diagnostic: "400".into(),
            },
            TelegramApiError::Rejected {
                status: 403,
                diagnostic: "403".into(),
            },
            TelegramApiError::UnauthorizedOrInvalid {
                status: 401,
                diagnostic: "401".into(),
            },
            TelegramApiError::UnauthorizedOrInvalid {
                status: 404,
                diagnostic: "404".into(),
            },
        ] {
            throttles.clear_soft_cooldown(&chat).await;
            io.chat_actions.lock().unwrap().clear();
            io.chat_action_outcomes
                .lock()
                .unwrap()
                .push_back((Duration::ZERO, Err(err)));
            let (_lease_nr, cancel_nr) = TypingLease::new();
            drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_nr, stop_rx.clone()).await;
            assert_eq!(io.chat_actions.lock().unwrap().len(), 1);
        }

        // 6. 释放 TypingLease 立即取消在途 send_chat_action 请求
        throttles.clear_soft_cooldown(&chat).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        *io.chat_action_gate.lock().unwrap() = Some((entered_tx, release_rx));
        let (lease_cancel, cancel_inflight) = TypingLease::new();
        let task_cancel = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let chat = chat.clone();
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat, io.as_ref(), &throttles, cancel_inflight, stop).await;
            })
        };
        entered_rx.await.unwrap();
        drop(lease_cancel);
        task_cancel.await.unwrap();

        // 7. u64::MAX retry_after 溢出 Instant 时不 panic，进入无限期退避并响应取消
        let chat_overflow = ChatKey::from_platform_id("tg", "703");
        io.chat_action_outcomes.lock().unwrap().push_back((
            Duration::ZERO,
            Err(TelegramApiError::RateLimited {
                retry_after: Some(Duration::from_secs(u64::MAX)),
                diagnostic: "429 overflow".into(),
            }),
        ));
        let (lease_ov, cancel_ov) = TypingLease::new();
        let task_ov = {
            let io = Arc::clone(&io);
            let throttles = Arc::clone(&throttles);
            let stop = stop_rx.clone();
            tokio::spawn(async move {
                drive_typing_loop(&chat_overflow, io.as_ref(), &throttles, cancel_ov, stop).await;
            })
        };
        tokio::task::yield_now().await;
        assert!(!task_ov.is_finished());
        drop(lease_ov);
        task_ov.await.unwrap();
    }
}
