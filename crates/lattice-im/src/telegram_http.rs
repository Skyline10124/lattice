// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 真实 Telegram Bot API HTTPS 客户端适配器：运行期校验并固定公网地址、使用启动期 TLS 信任根并脱敏全部错误。

use std::{sync::Mutex as StdMutex, time::Duration};

use lattice_server::ImToken;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, oneshot},
    task::JoinHandle,
};

use crate::{
    identity::{ChatKey, InboundId},
    redact::ImRedactor,
    telegram::{
        ALLOWED_UPDATES, OffsetTracker, RawUpdateEnvelope, TelegramApiError, TelegramBotCommand,
        TelegramBotCommandScope, TelegramChatAction, TelegramDownloadError, TelegramIo,
        TelegramPollBatch, chat_id_from_key,
    },
};

const TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";
const TELEGRAM_API_HOST: &str = "api.telegram.org";
const TELEGRAM_API_PORT: u16 = 443;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 真实 Telegram Bot API HTTPS 收发实现。
///
/// 构造时不解析 DNS 也不建立连接；首次发起请求时在阻塞线程池中执行 `net_guard` 校验与公网地址固定。
#[cfg(test)]
type BlockingBuildHook = Box<dyn FnOnce() + Send + 'static>;

pub(crate) struct TelegramHttpClient {
    token: ImToken,
    tls_roots_der: Vec<Vec<u8>>,
    redactor: ImRedactor,
    offsets: StdMutex<OffsetTracker>,
    client: Mutex<Option<reqwest::Client>>,
    blocking_builds: StdMutex<Vec<JoinHandle<()>>>,
    #[cfg(test)]
    blocking_hook: StdMutex<Option<BlockingBuildHook>>,
}

impl TelegramHttpClient {
    pub(crate) fn new(token: ImToken, tls_roots_der: Vec<Vec<u8>>, redactor: ImRedactor) -> Self {
        Self {
            token,
            tls_roots_der,
            redactor,
            offsets: StdMutex::new(OffsetTracker::default()),
            client: Mutex::new(None),
            blocking_builds: StdMutex::new(Vec::new()),
            #[cfg(test)]
            blocking_hook: StdMutex::new(None),
        }
    }

    async fn get_or_build_client(&self) -> Result<reqwest::Client, TelegramApiError> {
        let mut guard = self.client.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }

        let mut roots = Vec::with_capacity(self.tls_roots_der.len());
        for der in &self.tls_roots_der {
            if let Ok(cert) = reqwest::Certificate::from_der(der) {
                roots.push(cert);
            }
        }
        if roots.is_empty() {
            return Err(TelegramApiError::Retryable {
                diagnostic: "缺少可用的 TLS 信任根证书，拒绝发起 Telegram HTTPS 请求".into(),
            });
        }

        let redactor = self.redactor.clone();
        #[cfg(test)]
        let test_hook = self
            .blocking_hook
            .lock()
            .expect("测试阻塞钩子锁不应中毒")
            .take();

        let (tx, rx) = oneshot::channel();
        let handle = tokio::task::spawn_blocking(move || {
            lattice_server::with_component_panic_scope(|| {
                #[cfg(test)]
                if let Some(hook) = test_hook {
                    hook();
                }
                let result = (|| -> Result<reqwest::Client, TelegramApiError> {
                    net_guard::validate_base_url(TELEGRAM_API_BASE_URL).map_err(|err| {
                        TelegramApiError::Retryable {
                            diagnostic: format!(
                                "Telegram 端点地址校验未通过：{}",
                                redactor.sanitize_single_line(&err.to_string())
                            ),
                        }
                    })?;
                    let pinned = net_guard::resolve_public_socket_addrs(
                        TELEGRAM_API_HOST,
                        TELEGRAM_API_PORT,
                    )
                    .map_err(|err| TelegramApiError::Retryable {
                        diagnostic: format!(
                            "Telegram 端点公网地址解析失败：{}",
                            redactor.sanitize_single_line(&err.to_string())
                        ),
                    })?;
                    reqwest::Client::builder()
                        .no_proxy()
                        .redirect(reqwest::redirect::Policy::none())
                        .retry(protocol_nack_retry(TELEGRAM_API_HOST))
                        .tls_certs_only(roots)
                        .connect_timeout(CONNECT_TIMEOUT)
                        .resolve_to_addrs(TELEGRAM_API_HOST, &pinned)
                        .build()
                        .map_err(|err| TelegramApiError::Retryable {
                            diagnostic: format!(
                                "构造 Telegram HTTPS 客户端失败：{}",
                                redactor.redact_reqwest_error(err)
                            ),
                        })
                })();
                let _ = tx.send(result);
            });
        });

        {
            let mut builds = self
                .blocking_builds
                .lock()
                .expect("Telegram 阻塞构建任务锁不应中毒");
            builds.retain(|h| !h.is_finished());
            builds.push(handle);
        }

        let built = rx.await.map_err(|_| TelegramApiError::Retryable {
            diagnostic: "Telegram 地址解析阻塞任务异常中断".into(),
        })??;

        *guard = Some(built.clone());
        Ok(built)
    }

    async fn invalidate_client(&self) {
        let mut guard = self.client.lock().await;
        *guard = None;
    }

    async fn handle_transport_error(&self, error: reqwest::Error) -> TelegramApiError {
        self.invalidate_client().await;
        TelegramApiError::Retryable {
            diagnostic: self.redactor.redact_reqwest_error(error),
        }
    }
}

/// 与 `reqwest` 默认策略一致：仅重发服务端明确未处理的请求（HTTP/2 `GOAWAY(NO_ERROR)`、
/// `REFUSED_STREAM`，RFC 9113 §8.7），最多 2 次。显式替换默认策略以便每次协议层重发留
/// `WARN` 日志；日志仅记录原因，不输出包含机器人凭据的请求路径。
fn protocol_nack_retry(host: &'static str) -> reqwest::retry::Builder {
    reqwest::retry::for_host(host)
        .no_budget()
        .max_retries_per_request(2)
        .classify_fn(
            |req_rep| match req_rep.error().and_then(unprocessed_by_server) {
                Some(reason) => {
                    tracing::warn!(reason, "Telegram 服务端未处理请求，协议层自动重发");
                    req_rep.retryable()
                }
                None => req_rep.success(),
            },
        )
}

fn unprocessed_by_server(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut source = Some(error);
    while let Some(error) = source {
        if let Some(h2) = error.downcast_ref::<h2::Error>() {
            if !h2.is_remote() {
                return None;
            }
            return match h2.reason() {
                Some(h2::Reason::NO_ERROR) if h2.is_go_away() => Some("GOAWAY(NO_ERROR)"),
                Some(h2::Reason::REFUSED_STREAM) if h2.is_reset() => Some("REFUSED_STREAM"),
                _ => None,
            };
        }
        source = error.source();
    }
    None
}

#[derive(Serialize)]
struct GetUpdatesRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<i64>,
    timeout: u32,
    allowed_updates: &'a [&'static str],
}

#[derive(Serialize)]
struct SendMessageRequest<'a> {
    chat_id: i64,
    text: &'a str,
}

#[derive(Serialize)]
struct SendChatActionRequest {
    chat_id: i64,
    action: TelegramChatAction,
}

#[derive(Serialize)]
struct SendMessageDraftRequest<'a> {
    chat_id: i64,
    draft_id: i64,
    text: &'a str,
    can_stop: bool,
}

#[derive(Serialize)]
struct RichMessagePayload<'a> {
    html: &'a str,
}

#[derive(Serialize)]
struct SendRichMessageRequest<'a> {
    chat_id: i64,
    rich_message: RichMessagePayload<'a>,
}

#[derive(Serialize)]
struct SendRichMessageDraftRequest<'a> {
    chat_id: i64,
    draft_id: i64,
    rich_message: RichMessagePayload<'a>,
    can_stop: bool,
}

#[derive(Serialize)]
struct SetMyCommandsRequest<'a> {
    commands: &'a [TelegramBotCommand],
    scope: TelegramBotCommandScope,
}

#[derive(Serialize)]
struct GetFileRequest<'a> {
    file_id: &'a str,
}

#[derive(Deserialize)]
struct RawActionEnvelope {
    ok: bool,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct RawGetFileEnvelope {
    ok: bool,
    #[serde(default)]
    result: Option<RawTelegramFile>,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct RawTelegramFile {
    #[serde(default)]
    file_size: Option<u64>,
    #[serde(default)]
    file_path: Option<String>,
}

fn validate_file_path(file_path: &str) -> Result<Vec<&str>, TelegramDownloadError> {
    if file_path.is_empty()
        || file_path.starts_with('/')
        || file_path
            .chars()
            .any(|ch| matches!(ch, '\\' | '?' | '#') || ch.is_control())
    {
        return Err(TelegramDownloadError::InvalidFilePath);
    }
    let mut segments = Vec::new();
    for segment in file_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(TelegramDownloadError::InvalidFilePath);
        }
        segments.push(segment);
    }
    Ok(segments)
}

fn build_bot_method_url(
    base_url: &str,
    token: &str,
    method: &str,
) -> Result<reqwest::Url, TelegramApiError> {
    let mut url = reqwest::Url::parse(base_url).map_err(|_| TelegramApiError::Retryable {
        diagnostic: "解析 Telegram API 基础地址失败".into(),
    })?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| TelegramApiError::Retryable {
                diagnostic: "Telegram API 基础地址不支持路径分段".into(),
            })?;
        segments.push(&format!("bot{token}"));
        segments.push(method);
    }
    Ok(url)
}

fn build_file_download_url(
    base_url: &str,
    token: &str,
    path_segments: &[&str],
) -> Result<reqwest::Url, TelegramDownloadError> {
    let mut url = reqwest::Url::parse(base_url).map_err(|_| {
        TelegramDownloadError::Api(TelegramApiError::Retryable {
            diagnostic: "解析 Telegram API 基础地址失败".into(),
        })
    })?;
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            TelegramDownloadError::Api(TelegramApiError::Retryable {
                diagnostic: "Telegram API 基础地址不支持路径分段".into(),
            })
        })?;
        segments.push("file");
        segments.push(&format!("bot{token}"));
        for seg in path_segments {
            segments.push(seg);
        }
    }
    Ok(url)
}

#[derive(Deserialize)]
struct RawTelegramErrorBody {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<RawResponseParameters>,
}

#[derive(Deserialize)]
struct RawResponseParameters {
    #[serde(default)]
    retry_after: Option<u64>,
}

/// 将非 2xx HTTP 状态码、响应头与错误响应体归类为脱敏后的 `TelegramApiError`。
pub(crate) fn classify_http_failure(
    status: u16,
    retry_after_header: Option<&str>,
    body: &[u8],
    redactor: &ImRedactor,
) -> TelegramApiError {
    let parsed = serde_json::from_slice::<RawTelegramErrorBody>(body).ok();
    let raw_desc = parsed
        .as_ref()
        .and_then(|b| b.description.as_deref())
        .unwrap_or("");
    let cleaned_desc = redactor.sanitize_single_line(raw_desc);
    let diagnostic = if cleaned_desc.is_empty() {
        format!("Telegram 返回 HTTP {status}")
    } else {
        format!("Telegram 返回 HTTP {status}：{cleaned_desc}")
    };

    if status == 429 {
        let body_retry = parsed
            .as_ref()
            .and_then(|b| b.parameters.as_ref())
            .and_then(|p| p.retry_after);
        let header_retry = retry_after_header.and_then(|v| v.trim().parse::<u64>().ok());
        let retry_secs = body_retry.or(header_retry);
        return TelegramApiError::RateLimited {
            retry_after: retry_secs.map(Duration::from_secs),
            diagnostic,
        };
    }
    if (500..=599).contains(&status) {
        return TelegramApiError::Retryable { diagnostic };
    }
    if matches!(status, 400 | 403) {
        return TelegramApiError::Rejected { status, diagnostic };
    }
    TelegramApiError::UnauthorizedOrInvalid { status, diagnostic }
}

async fn read_bounded_bytes(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, reqwest::Error> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

impl TelegramHttpClient {
    async fn classify_error_response(&self, response: reqwest::Response) -> TelegramApiError {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        // 读取有界错误正文仅作为补充诊断：若正文读取中途断开，仍触发连接池重建与脱敏，
        // 并以空字节保留已收到的 HTTP 状态码与 Retry-After 头，绝不将 400/404 退化为可重试错误或丢弃 429 退避时长。
        let err_bytes = match read_bounded_bytes(response, MAX_ERROR_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = self.handle_transport_error(err).await;
                Vec::new()
            }
        };
        classify_http_failure(
            status.as_u16(),
            retry_after.as_deref(),
            &err_bytes,
            &self.redactor,
        )
    }

    async fn send_post_json_response<B: Serialize + Sync>(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        method: &str,
        timeout: Duration,
        body: &B,
    ) -> Result<reqwest::Response, TelegramApiError> {
        let url = build_bot_method_url(base_url, self.token.as_str(), method)?;
        let response = match client.post(url).timeout(timeout).json(body).send().await {
            Ok(resp) => resp,
            Err(err) => return Err(self.handle_transport_error(err).await),
        };

        if !response.status().is_success() {
            return Err(self.classify_error_response(response).await);
        }

        Ok(response)
    }

    async fn post_json_with_base<B: Serialize + Sync>(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        method: &str,
        timeout: Duration,
        body: &B,
    ) -> Result<(Option<String>, Vec<u8>), TelegramApiError> {
        let response = self
            .send_post_json_response(client, base_url, method, timeout, body)
            .await?;

        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        match response.bytes().await {
            Ok(b) => Ok((retry_after, b.to_vec())),
            Err(err) => Err(self.handle_transport_error(err).await),
        }
    }

    async fn post_and_read_success_bytes<B: Serialize + Sync>(
        &self,
        method: &str,
        timeout: Duration,
        body: &B,
    ) -> Result<Vec<u8>, TelegramApiError> {
        let client = self.get_or_build_client().await?;
        let (_, payload_bytes) = self
            .post_json_with_base(&client, TELEGRAM_API_BASE_URL, method, timeout, body)
            .await?;
        Ok(payload_bytes)
    }

    fn check_unit_action_envelope(
        &self,
        method: &str,
        retry_after: Option<&str>,
        payload_bytes: &[u8],
        envelope: &RawActionEnvelope,
    ) -> Result<(), TelegramApiError> {
        if !envelope.ok {
            if let Some(code) = envelope
                .error_code
                .and_then(|c| u16::try_from(c).ok())
                .filter(|&c| c >= 400)
            {
                return Err(classify_http_failure(
                    code,
                    retry_after,
                    payload_bytes,
                    &self.redactor,
                ));
            }
            let desc = envelope
                .description
                .as_deref()
                .map(|d| self.redactor.sanitize_single_line(d))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "ok=false".into());
            return Err(TelegramApiError::Retryable {
                diagnostic: format!("Telegram {method} 返回非成功包：{desc}"),
            });
        }
        Ok(())
    }

    async fn post_unit_action_with_base<B: Serialize + Sync>(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        method: &str,
        body: &B,
    ) -> Result<(), TelegramApiError> {
        let (retry_after, payload_bytes) = self
            .post_json_with_base(client, base_url, method, ACTION_TIMEOUT, body)
            .await?;
        let envelope: RawActionEnvelope =
            serde_json::from_slice(&payload_bytes).map_err(|_| TelegramApiError::Retryable {
                diagnostic: format!("解析 Telegram {method} 响应 JSON 失败"),
            })?;
        self.check_unit_action_envelope(method, retry_after.as_deref(), &payload_bytes, &envelope)
    }

    async fn set_my_commands_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        commands: &[TelegramBotCommand],
        scope: TelegramBotCommandScope,
    ) -> Result<(), TelegramApiError> {
        let body = SetMyCommandsRequest { commands, scope };
        self.post_unit_action_with_base(client, base_url, "setMyCommands", &body)
            .await
    }

    async fn send_chat_action_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        chat: &ChatKey,
        action: TelegramChatAction,
    ) -> Result<(), TelegramApiError> {
        let chat_id = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let body = SendChatActionRequest { chat_id, action };
        self.post_unit_action_with_base(client, base_url, "sendChatAction", &body)
            .await
    }

    async fn send_message_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        chat: &ChatKey,
        text: &str,
    ) -> Result<(), TelegramApiError> {
        let chat_id = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let body = SendMessageRequest { chat_id, text };
        self.post_message_with_base(client, base_url, chat, "sendMessage", &body)
            .await
    }

    async fn send_rich_message_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        chat: &ChatKey,
        html: &str,
    ) -> Result<(), TelegramApiError> {
        let chat_id = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let body = SendRichMessageRequest {
            chat_id,
            rich_message: RichMessagePayload { html },
        };
        self.post_message_with_base(client, base_url, chat, "sendRichMessage", &body)
            .await
    }

    async fn post_message_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        chat: &ChatKey,
        method: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<(), TelegramApiError> {
        let response = self
            .send_post_json_response(client, base_url, method, ACTION_TIMEOUT, body)
            .await?;
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        // `sendMessage` 与 `sendRichMessage` 无客户端幂等键：收到 HTTP 2xx 响应头后再读正文中断或 JSON 截断，
        // 服务端通常已完成投递；仅失效缓存客户端并记录脱敏告警，不再重发以免双发。
        let payload_bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                self.invalidate_client().await;
                let diagnostic = self.redactor.redact_reqwest_error(err);
                tracing::warn!(
                    chat = %chat,
                    diagnostic = %diagnostic,
                    method,
                    "Telegram 消息发送已收到 2xx 响应头但读取响应体中断，视为已送达不再重发"
                );
                return Ok(());
            }
        };
        let envelope: RawActionEnvelope = match serde_json::from_slice(&payload_bytes) {
            Ok(envelope) => envelope,
            Err(_) => {
                self.invalidate_client().await;
                tracing::warn!(
                    chat = %chat,
                    method,
                    "Telegram 消息发送已收到 2xx 响应头但响应体 JSON 不完整，视为已送达不再重发"
                );
                return Ok(());
            }
        };
        self.check_unit_action_envelope(method, retry_after.as_deref(), &payload_bytes, &envelope)
    }

    async fn send_message_draft_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        body: &SendMessageDraftRequest<'_>,
    ) -> Result<(), TelegramApiError> {
        self.post_unit_action_with_base(client, base_url, "sendMessageDraft", body)
            .await
    }

    async fn send_rich_message_draft_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        chat: &ChatKey,
        draft_id: i64,
        html: &str,
        can_stop: bool,
    ) -> Result<(), TelegramApiError> {
        let chat_id = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let body = SendRichMessageDraftRequest {
            chat_id,
            draft_id,
            rich_message: RichMessagePayload { html },
            can_stop,
        };
        self.post_unit_action_with_base(client, base_url, "sendRichMessageDraft", &body)
            .await
    }

    async fn download_file_with_base(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TelegramDownloadError> {
        let get_file_url = build_bot_method_url(base_url, self.token.as_str(), "getFile")
            .map_err(TelegramDownloadError::Api)?;
        let meta_resp = match client
            .post(get_file_url)
            .timeout(ACTION_TIMEOUT)
            .json(&GetFileRequest { file_id })
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return Err(TelegramDownloadError::Api(
                    self.handle_transport_error(err).await,
                ));
            }
        };

        let meta_status = meta_resp.status();
        if !meta_status.is_success() {
            return Err(TelegramDownloadError::Api(
                self.classify_error_response(meta_resp).await,
            ));
        }

        let meta_retry_after = meta_resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let meta_bytes = match read_bounded_bytes(meta_resp, MAX_ERROR_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(TelegramDownloadError::Api(
                    self.handle_transport_error(err).await,
                ));
            }
        };

        let envelope: RawGetFileEnvelope = serde_json::from_slice(&meta_bytes).map_err(|_| {
            TelegramDownloadError::Api(TelegramApiError::Retryable {
                diagnostic: "解析 Telegram getFile 响应 JSON 失败".into(),
            })
        })?;

        if !envelope.ok {
            if let Some(code) = envelope
                .error_code
                .and_then(|c| u16::try_from(c).ok())
                .filter(|&c| c >= 400)
            {
                return Err(TelegramDownloadError::Api(classify_http_failure(
                    code,
                    meta_retry_after.as_deref(),
                    &meta_bytes,
                    &self.redactor,
                )));
            }
            let desc = envelope
                .description
                .as_deref()
                .map(|d| self.redactor.sanitize_single_line(d))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "ok=false".into());
            return Err(TelegramDownloadError::Api(TelegramApiError::Retryable {
                diagnostic: format!("Telegram getFile 返回非成功包：{desc}"),
            }));
        }

        let Some(file_meta) = envelope.result else {
            return Err(TelegramDownloadError::InvalidFilePath);
        };
        if file_meta
            .file_size
            .is_some_and(|size| size > max_bytes as u64)
        {
            return Err(TelegramDownloadError::TooLarge);
        }
        let Some(raw_file_path) = file_meta.file_path.as_deref() else {
            return Err(TelegramDownloadError::InvalidFilePath);
        };
        let path_segments = validate_file_path(raw_file_path)?;

        let download_url = build_file_download_url(base_url, self.token.as_str(), &path_segments)?;
        let file_resp = match client
            .get(download_url)
            .timeout(ACTION_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return Err(TelegramDownloadError::Api(
                    self.handle_transport_error(err).await,
                ));
            }
        };

        if !file_resp.status().is_success() {
            return Err(TelegramDownloadError::Api(
                self.classify_error_response(file_resp).await,
            ));
        }

        if file_resp
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(TelegramDownloadError::TooLarge);
        }

        let bytes = match read_bounded_bytes(file_resp, max_bytes.saturating_add(1)).await {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(TelegramDownloadError::Api(
                    self.handle_transport_error(err).await,
                ));
            }
        };
        if bytes.len() > max_bytes {
            return Err(TelegramDownloadError::TooLarge);
        }
        Ok(bytes)
    }
}

#[async_trait::async_trait]
impl TelegramIo for TelegramHttpClient {
    async fn get_updates(&self, timeout_secs: u32) -> Result<TelegramPollBatch, TelegramApiError> {
        let offset = self
            .offsets
            .lock()
            .expect("Telegram offset 锁不应中毒")
            .next_offset();
        let poll_timeout = Duration::from_secs(u64::from(timeout_secs).saturating_add(20));
        let body = GetUpdatesRequest {
            offset,
            timeout: timeout_secs,
            allowed_updates: &ALLOWED_UPDATES,
        };

        let payload_bytes = self
            .post_and_read_success_bytes("getUpdates", poll_timeout, &body)
            .await?;
        decode_and_filter_updates(&payload_bytes, &self.offsets, &self.redactor)
    }

    async fn set_my_commands(
        &self,
        commands: &[TelegramBotCommand],
        scope: TelegramBotCommandScope,
    ) -> Result<(), TelegramApiError> {
        let client = self.get_or_build_client().await?;
        self.set_my_commands_with_base(&client, TELEGRAM_API_BASE_URL, commands, scope)
            .await
    }

    fn acknowledge(&self, inbound_ids: &[InboundId]) {
        let mut tracker = self.offsets.lock().expect("Telegram offset 锁不应中毒");
        for inbound_id in inbound_ids {
            tracker.ack_inbound(inbound_id);
        }
    }

    fn is_acknowledged(&self, inbound_id: &InboundId) -> bool {
        self.offsets
            .lock()
            .expect("Telegram offset 锁不应中毒")
            .is_acked_inbound(inbound_id)
    }

    async fn send_message(&self, chat: &ChatKey, text: &str) -> Result<(), TelegramApiError> {
        let _ = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let client = self.get_or_build_client().await?;
        self.send_message_with_base(&client, TELEGRAM_API_BASE_URL, chat, text)
            .await
    }

    async fn send_chat_action(
        &self,
        chat: &ChatKey,
        action: TelegramChatAction,
    ) -> Result<(), TelegramApiError> {
        let _ = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let client = self.get_or_build_client().await?;
        self.send_chat_action_with_base(&client, TELEGRAM_API_BASE_URL, chat, action)
            .await
    }

    async fn send_message_draft(
        &self,
        chat: &ChatKey,
        draft_id: i64,
        text: &str,
        can_stop: bool,
    ) -> Result<(), TelegramApiError> {
        let chat_id = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let client = self.get_or_build_client().await?;
        let body = SendMessageDraftRequest {
            chat_id,
            draft_id,
            text,
            can_stop,
        };
        self.send_message_draft_with_base(&client, TELEGRAM_API_BASE_URL, &body)
            .await
    }

    async fn send_rich_message(&self, chat: &ChatKey, html: &str) -> Result<(), TelegramApiError> {
        let _ = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let client = self.get_or_build_client().await?;
        self.send_rich_message_with_base(&client, TELEGRAM_API_BASE_URL, chat, html)
            .await
    }

    async fn send_rich_message_draft(
        &self,
        chat: &ChatKey,
        draft_id: i64,
        html: &str,
        can_stop: bool,
    ) -> Result<(), TelegramApiError> {
        let _ = chat_id_from_key(chat).map_err(|reason| TelegramApiError::Rejected {
            status: 400,
            diagnostic: reason.to_owned(),
        })?;
        let client = self.get_or_build_client().await?;
        self.send_rich_message_draft_with_base(
            &client,
            TELEGRAM_API_BASE_URL,
            chat,
            draft_id,
            html,
            can_stop,
        )
        .await
    }

    async fn download_file(
        &self,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TelegramDownloadError> {
        let client = self
            .get_or_build_client()
            .await
            .map_err(TelegramDownloadError::Api)?;
        self.download_file_with_base(&client, TELEGRAM_API_BASE_URL, file_id, max_bytes)
            .await
    }

    async fn drain(&self) {
        let handles = {
            let mut builds = self
                .blocking_builds
                .lock()
                .expect("Telegram 阻塞构建任务锁不应中毒");
            std::mem::take(&mut *builds)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

fn decode_and_filter_updates(
    payload_bytes: &[u8],
    offsets: &StdMutex<OffsetTracker>,
    redactor: &ImRedactor,
) -> Result<TelegramPollBatch, TelegramApiError> {
    let envelope: RawUpdateEnvelope =
        serde_json::from_slice(payload_bytes).map_err(|_| TelegramApiError::Retryable {
            diagnostic: "解析 Telegram getUpdates 响应 JSON 失败".into(),
        })?;
    if !envelope.ok {
        let desc = envelope
            .description
            .as_deref()
            .map(|d| redactor.sanitize_single_line(d))
            .unwrap_or_else(|| "ok=false".into());
        return Err(TelegramApiError::Retryable {
            diagnostic: format!("Telegram getUpdates 返回非成功包：{desc}"),
        });
    }

    let had_raw_updates = !envelope.result.is_empty();
    let mut tracker = offsets.lock().expect("Telegram offset 锁不应中毒");
    let mut seen_in_batch = std::collections::BTreeSet::new();
    let updates = envelope
        .result
        .into_iter()
        .filter(|raw| seen_in_batch.insert(raw.update_id) && tracker.record_received(raw.update_id))
        .map(|u| u.into_domain())
        .collect();
    Ok(TelegramPollBatch {
        updates,
        had_raw_updates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_429_5xx_400_403_and_401_with_redaction() {
        let token = ImToken::parse("secret-bot-token").unwrap();
        let redactor = ImRedactor::new([token]);

        let rate_body = br#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry secret-bot-token","parameters":{"retry_after":7}}"#;
        let rate_err = classify_http_failure(429, Some("3"), rate_body, &redactor);
        assert_eq!(
            rate_err,
            TelegramApiError::RateLimited {
                retry_after: Some(Duration::from_secs(7)),
                diagnostic: "Telegram 返回 HTTP 429：Too Many Requests: retry [REDACTED]".into(),
            }
        );

        let header_fallback_err = classify_http_failure(429, Some("12"), b"{}", &redactor);
        assert_eq!(
            header_fallback_err,
            TelegramApiError::RateLimited {
                retry_after: Some(Duration::from_secs(12)),
                diagnostic: "Telegram 返回 HTTP 429".into(),
            }
        );

        let server_err = classify_http_failure(502, None, b"bad gateway", &redactor);
        assert!(matches!(server_err, TelegramApiError::Retryable { .. }));

        for status in [400, 403] {
            let rejected = classify_http_failure(
                status,
                None,
                br#"{"ok":false,"description":"Forbidden: bot was blocked by the user"}"#,
                &redactor,
            );
            assert!(
                matches!(rejected, TelegramApiError::Rejected { status: s, .. } if s == status),
                "HTTP {status} 应归类为平台拒收终态"
            );
        }

        let unauth = classify_http_failure(
            401,
            None,
            br#"{"ok":false,"description":"Unauthorized secret-bot-token"}"#,
            &redactor,
        );
        assert!(matches!(
            unauth,
            TelegramApiError::UnauthorizedOrInvalid { status: 401, ref diagnostic }
                if !diagnostic.contains("secret-bot-token")
        ));
    }

    #[tokio::test]
    async fn rejects_https_requests_when_tls_roots_are_empty() {
        let token = ImToken::parse("123:test-token").unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let client = TelegramHttpClient::new(token, Vec::new(), redactor);

        let err = client
            .get_updates(1)
            .await
            .expect_err("空 TLS 根证书集合必须拒绝发起 HTTPS 请求");
        assert!(
            err.diagnostic().contains("TLS 信任根"),
            "错误说明应指出缺少可用 TLS 根证书: {}",
            err.diagnostic()
        );

        let sync_err = client
            .set_my_commands(
                &crate::telegram::visible_bot_commands(),
                TelegramBotCommandScope::AllPrivateChats,
            )
            .await
            .expect_err("空 TLS 根证书集合必须拒绝发起 setMyCommands HTTPS 请求");
        assert!(
            sync_err.diagnostic().contains("TLS 信任根"),
            "setMyCommands 错误说明应指出缺少可用 TLS 根证书: {}",
            sync_err.diagnostic()
        );
    }

    #[tokio::test]
    async fn drain_waits_for_in_flight_blocking_setup_after_request_is_cancelled() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        // 构造一张合法自签 ECDSA DER 根证书，使 get_or_build_client 通过前置检查并进入 spawn_blocking
        let sample_der: Vec<u8> = vec![
            48, 130, 1, 116, 48, 130, 1, 25, 160, 3, 2, 1, 2, 2, 20, 33, 97, 84, 84, 47, 177, 1,
            163, 47, 123, 129, 164, 47, 61, 49, 167, 183, 85, 115, 153, 48, 10, 6, 8, 42, 134, 72,
            206, 61, 4, 3, 2, 48, 15, 49, 13, 48, 11, 6, 3, 85, 4, 3, 12, 4, 116, 101, 115, 116,
            48, 30, 23, 13, 50, 54, 49, 49, 49, 52, 50, 51, 53, 49, 51, 48, 90, 23, 13, 51, 54, 49,
            49, 49, 49, 50, 51, 53, 49, 51, 48, 90, 48, 15, 49, 13, 48, 11, 6, 3, 85, 4, 3, 12, 4,
            116, 101, 115, 116, 48, 89, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134,
            72, 206, 61, 3, 1, 7, 3, 66, 0, 4, 175, 141, 1, 119, 152, 135, 224, 133, 230, 62, 147,
            228, 20, 76, 50, 19, 97, 89, 110, 35, 167, 79, 34, 100, 231, 110, 55, 235, 155, 164,
            103, 179, 232, 53, 242, 143, 55, 14, 34, 113, 214, 121, 15, 242, 85, 86, 247, 116, 187,
            37, 56, 76, 91, 184, 205, 91, 25, 159, 198, 45, 106, 251, 109, 50, 163, 83, 48, 81, 48,
            29, 6, 3, 85, 29, 14, 4, 22, 4, 20, 116, 78, 59, 75, 22, 17, 147, 197, 49, 98, 20, 18,
            204, 54, 34, 49, 123, 79, 141, 110, 48, 31, 6, 3, 85, 29, 35, 4, 24, 48, 22, 128, 20,
            116, 78, 59, 75, 22, 17, 147, 197, 49, 98, 20, 18, 204, 54, 34, 49, 123, 79, 141, 110,
            48, 15, 6, 3, 85, 29, 19, 1, 1, 255, 4, 5, 48, 3, 1, 1, 255, 48, 10, 6, 8, 42, 134, 72,
            206, 61, 4, 3, 2, 3, 73, 0, 48, 70, 2, 33, 0, 136, 234, 163, 133, 47, 53, 106, 41, 70,
            206, 234, 253, 217, 239, 246, 199, 14, 158, 237, 221, 14, 93, 35, 58, 239, 57, 233,
            141, 146, 80, 122, 6, 2, 33, 0, 218, 225, 26, 59, 116, 246, 160, 86, 82, 12, 208, 141,
            252, 164, 218, 13, 178, 160, 254, 177, 251, 27, 69, 11, 108, 36, 58, 187, 158, 28, 217,
            103,
        ];
        let token = ImToken::parse("123:test-token").unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let client = TelegramHttpClient::new(token, vec![sample_der], redactor);

        let (entered_tx, entered_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_in_hook = Arc::clone(&finished);

        *client.blocking_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            finished_in_hook.store(true, Ordering::SeqCst);
        }));

        {
            let mut req_fut = Box::pin(client.get_updates(1));
            tokio::select! {
                _ = entered_rx => {}
                _ = &mut req_fut => panic!("阻塞钩子释放前 get_updates 不应提前完成"),
            }
            // 丢弃请求 future（模拟收到停止信号中断轮询）
        }
        assert!(
            !finished.load(Ordering::SeqCst),
            "释放阻塞钩子前后台阻塞任务仍应在运行"
        );

        let drain_task = tokio::spawn(async move {
            client.drain().await;
            finished.load(Ordering::SeqCst)
        });
        tokio::task::yield_now().await;
        assert!(
            !drain_task.is_finished(),
            "后台阻塞任务未退出前 drain() 不得提前返回"
        );

        release_tx.send(()).unwrap();
        let saw_finished = drain_task.await.expect("drain 任务不应 panic");
        assert!(saw_finished, "drain() 返回时阻塞任务必须已完成");
    }

    #[test]
    fn decode_and_filter_updates_drops_acknowledged_commands_redelivered_behind_blocked_head() {
        let token = ImToken::parse("123:test-token").unwrap();
        let redactor = ImRedactor::new([token]);
        let offsets = StdMutex::new(OffsetTracker::default());

        // 真正空响应 {"ok":true,"result":[]}：updates 为空且 had_raw_updates 为 false
        let empty_batch =
            decode_and_filter_updates(br#"{"ok":true,"result":[]}"#, &offsets, &redactor).unwrap();
        assert!(
            empty_batch.updates.is_empty() && !empty_batch.had_raw_updates,
            "真正空长轮询响应应返回 updates 为空且 had_raw_updates 为 false"
        );

        let batch1 = r#"{
            "ok": true,
            "result": [
                {"update_id": 50, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "排队中的普通消息"}},
                {"update_id": 51, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/help"}},
                {"update_id": 52, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/cancel"}}
            ]
        }"#;
        let first = decode_and_filter_updates(batch1.as_bytes(), &offsets, &redactor).unwrap();
        assert!(first.had_raw_updates);
        assert_eq!(first.updates.len(), 3);

        // 模拟 50 仍在排队未确认，51（/help）与 52（/cancel）收到即确认：offset 仍为 None
        {
            let mut guard = offsets.lock().unwrap();
            guard.ack_inbound(&first.updates[1].inbound_id);
            guard.ack_inbound(&first.updates[2].inbound_id);
            assert_eq!(guard.next_offset(), None);
        }

        // 原始 result 全部为已确认重投 [51, 52]：全部被 OffsetTracker 过滤后 updates 为空，但 had_raw_updates 仍为 true
        let pure_acked_batch = r#"{
            "ok": true,
            "result": [
                {"update_id": 51, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/help"}},
                {"update_id": 52, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/cancel"}}
            ]
        }"#;
        let pure_acked =
            decode_and_filter_updates(pure_acked_batch.as_bytes(), &offsets, &redactor).unwrap();
        assert!(
            pure_acked.updates.is_empty() && pure_acked.had_raw_updates,
            "原始 result 全被 OffsetTracker 过滤时必须保留 had_raw_updates == true 以触发空轮询节流"
        );

        // 下一轮 getUpdates 重投 [50, 51, 52] 并附带新到达的 53：已确认的 51、52 必须在返回前被过滤掉
        let batch2 = r#"{
            "ok": true,
            "result": [
                {"update_id": 50, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "排队中的普通消息"}},
                {"update_id": 51, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/help"}},
                {"update_id": 52, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/cancel"}},
                {"update_id": 53, "message": {"chat": {"id": 1, "type": "private"}, "from": {"id": 9}, "text": "/status"}}
            ]
        }"#;
        let second = decode_and_filter_updates(batch2.as_bytes(), &offsets, &redactor).unwrap();
        assert!(second.had_raw_updates);
        let ids: Vec<String> = second
            .updates
            .iter()
            .map(|u| u.inbound_id.to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["tg:50".to_string(), "tg:53".to_string()],
            "前序更新挡住 offset 时，已确认的 /help 与 /cancel 重投不得再次进入网关分发"
        );
    }

    #[test]
    fn validates_telegram_file_path_against_traversal_delimiters_and_control_chars() {
        assert_eq!(
            validate_file_path("file_0.jpg"),
            Ok(vec!["file_0.jpg"]),
            "单段合法相对路径应通过校验"
        );
        assert_eq!(
            validate_file_path("photos/sub_dir/file_12.png"),
            Ok(vec!["photos", "sub_dir", "file_12.png"]),
            "多段合法相对路径应按斜杠分段通过校验"
        );

        let rejected = [
            "",
            "/",
            "/photos/a.jpg",
            "photos/a.jpg/",
            "photos//a.jpg",
            ".",
            "..",
            "photos/./a.jpg",
            "photos/../bot123/getMe",
            "../a.jpg",
            "photos/..",
            "photos\\a.jpg",
            "photos/a.jpg?token=leak",
            "photos/a.jpg#frag",
            "photos/a\0.jpg",
            "photos/a\n.jpg",
            "photos/a\r.jpg",
            "photos/a\t.jpg",
            "photos/a\x7f.jpg",
        ];
        for bad in rejected {
            assert_eq!(
                validate_file_path(bad),
                Err(TelegramDownloadError::InvalidFilePath),
                "非法 file_path {bad:?} 必须被拒绝"
            );
        }
    }

    async fn read_raw_http_head_and_body(sock: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        use tokio::io::AsyncReadExt;

        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(sock.read_u8().await.expect("读取 HTTP 请求头应成功"));
        }
        let head_str = String::from_utf8(head).expect("HTTP 请求头应为 UTF-8");
        let request_line = head_str.lines().next().unwrap_or("").to_owned();
        let content_len: usize = head_str
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            sock.read_exact(&mut body)
                .await
                .expect("读取 HTTP 请求体应成功");
        }
        (request_line, body)
    }

    #[tokio::test]
    async fn download_file_enforces_size_bounds_aborts_oversized_stream_and_never_leaks_token() {
        use std::sync::Arc;
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        const SECRET_TOKEN: &str = "777888:ULTRA_SECRET_DOWNLOAD_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. getFile 声明 file_size 超限时立即短路返回 TooLarge，服务端持续监听直至客户端返回后确认零 GET 请求
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let recorded_requests = Arc::new(StdMutex::new(Vec::<String>::new()));
            let recorded_srv = Arc::clone(&recorded_requests);
            let (stop_srv_tx, mut stop_srv_rx) = oneshot::channel::<()>();
            let srv = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut stop_srv_rx => break,
                        accepted = listener.accept() => {
                            let (mut sock, _) = accepted.unwrap();
                            let (req_line, req_body) = read_raw_http_head_and_body(&mut sock).await;
                            recorded_srv.lock().unwrap().push(req_line.clone());
                            if req_line.starts_with("POST ") {
                                let parsed: serde_json::Value = serde_json::from_slice(&req_body).unwrap();
                                assert_eq!(parsed["file_id"], "oversized_meta");
                                let json = r#"{"ok":true,"result":{"file_id":"oversized_meta","file_size":1025,"file_path":"photos/huge.png"}}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                                    json.len()
                                );
                                sock.write_all(resp.as_bytes()).await.unwrap();
                            } else {
                                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .await
                                    .unwrap();
                            }
                        }
                    }
                }
            });

            let err = tg_client
                .download_file_with_base(&raw_http, &base, "oversized_meta", 1024)
                .await
                .expect_err("声明 file_size 超限必须直接拒绝");
            assert_eq!(err, TelegramDownloadError::TooLarge);
            let _ = stop_srv_tx.send(());
            srv.await.unwrap();
            let requests = recorded_requests.lock().unwrap().clone();
            assert_eq!(
                requests,
                vec![format!("POST /bot{SECRET_TOKEN}/getFile HTTP/1.1")],
                "getFile 声明超限时客户端绝不得发起任何 GET 请求"
            );
        }

        // 2. getFile 返回非法 file_path 时立即返回 InvalidFilePath，服务端持续监听直至客户端返回后确认零 GET 请求
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let recorded_requests = Arc::new(StdMutex::new(Vec::<String>::new()));
            let recorded_srv = Arc::clone(&recorded_requests);
            let (stop_srv_tx, mut stop_srv_rx) = oneshot::channel::<()>();
            let srv = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut stop_srv_rx => break,
                        accepted = listener.accept() => {
                            let (mut sock, _) = accepted.unwrap();
                            let (req_line, _) = read_raw_http_head_and_body(&mut sock).await;
                            recorded_srv.lock().unwrap().push(req_line.clone());
                            if req_line.starts_with("POST ") {
                                let json = r#"{"ok":true,"result":{"file_id":"bad_path","file_path":"photos/../botleak"}}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                                    json.len()
                                );
                                sock.write_all(resp.as_bytes()).await.unwrap();
                            } else {
                                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .await
                                    .unwrap();
                            }
                        }
                    }
                }
            });

            let err = tg_client
                .download_file_with_base(&raw_http, &base, "bad_path", 1024)
                .await
                .expect_err("路径穿越 file_path 必须拒绝");
            assert_eq!(err, TelegramDownloadError::InvalidFilePath);
            let _ = stop_srv_tx.send(());
            srv.await.unwrap();
            let requests = recorded_requests.lock().unwrap().clone();
            assert_eq!(
                requests,
                vec![format!("POST /bot{SECRET_TOKEN}/getFile HTTP/1.1")],
                "getFile 返回非法 file_path 时客户端绝不得发起任何 GET 请求"
            );
        }

        // 3. 恰好等于 max_bytes 的流式下载成功，且核验 GET /file/bot<token>/<file_path> 路径拼接
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let payload = vec![0x5Au8; 1024];
            let payload_srv = payload.clone();
            let srv = tokio::spawn(async move {
                let (mut s1, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut s1).await;
                let json = r#"{"ok":true,"result":{"file_id":"exact_1k","file_size":1024,"file_path":"photos/sub/exact.png"}}"#;
                let r1 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                s1.write_all(r1.as_bytes()).await.unwrap();
                drop(s1);

                let (mut s2, _) = listener.accept().await.unwrap();
                let (req_line, _) = read_raw_http_head_and_body(&mut s2).await;
                assert_eq!(
                    req_line,
                    format!("GET /file/bot{SECRET_TOKEN}/photos/sub/exact.png HTTP/1.1")
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                s2.write_all(head.as_bytes()).await.unwrap();
                s2.write_all(&payload_srv).await.unwrap();
            });

            let got = tg_client
                .download_file_with_base(&raw_http, &base, "exact_1k", 1024)
                .await
                .expect("恰好等于上限的响应体应完整下载成功");
            assert_eq!(got, payload);
            srv.await.unwrap();
        }

        // 4. 无 Content-Length 的 chunked 响应流在读到 max_bytes + 1 字节时立即中断连接，不等待后续流结束
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (_hold_tx, hold_rx) = oneshot::channel::<()>();
            let srv = tokio::spawn(async move {
                let (mut s1, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut s1).await;
                let json = r#"{"ok":true,"result":{"file_id":"stream_overflow","file_path":"photos/stream.png"}}"#;
                let r1 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                s1.write_all(r1.as_bytes()).await.unwrap();
                drop(s1);

                let (mut s2, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut s2).await;
                s2.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
                )
                .await
                .unwrap();
                // 写出 513 字节分块（超过 max_bytes = 512 一字节），随后故意挂起不发送结束块
                let over_chunk = vec![b'X'; 513];
                s2.write_all(format!("{:X}\r\n", over_chunk.len()).as_bytes())
                    .await
                    .unwrap();
                s2.write_all(&over_chunk).await.unwrap();
                s2.write_all(b"\r\n").await.unwrap();
                s2.flush().await.unwrap();
                let _ = hold_rx.await;
            });

            let err = tokio::time::timeout(
                Duration::from_secs(3),
                tg_client.download_file_with_base(&raw_http, &base, "stream_overflow", 512),
            )
            .await
            .expect("读取到 max_bytes + 1 后必须立即中断流返回，不得阻塞等待流结束")
            .expect_err("超过上限 1 字节必须返回 TooLarge");
            assert_eq!(err, TelegramDownloadError::TooLarge);
            srv.abort();
        }

        // 5. 状态码分类（400/404/429/5xx，含 HTTP 200 ok=false 带 error_code）与传输异常零凭据泄露
        for (mode, expected_check) in [
            ("http_400", "rejected_400"),
            ("ok_false_404", "unauth_404"),
            ("file_429", "rate_429"),
            ("file_503", "retryable"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut s1, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut s1).await;
                match mode {
                    "http_400" => {
                        let body = format!(
                            r#"{{"ok":false,"error_code":400,"description":"Bad Request: invalid file_id {SECRET_TOKEN}"}}"#
                        );
                        let r = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        s1.write_all(r.as_bytes()).await.unwrap();
                    }
                    "ok_false_404" => {
                        let body = format!(
                            r#"{{"ok":false,"error_code":404,"description":"Not Found {SECRET_TOKEN}"}}"#
                        );
                        let r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        s1.write_all(r.as_bytes()).await.unwrap();
                    }
                    _ => {
                        let json =
                            r#"{"ok":true,"result":{"file_id":"f","file_path":"photos/a.png"}}"#;
                        let r1 = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        s1.write_all(r1.as_bytes()).await.unwrap();
                        drop(s1);

                        let (mut s2, _) = listener.accept().await.unwrap();
                        let _ = read_raw_http_head_and_body(&mut s2).await;
                        if mode == "file_429" {
                            let body = format!(
                                r#"{{"ok":false,"error_code":429,"description":"Too Many Requests {SECRET_TOKEN}","parameters":{{"retry_after":9}}}}"#
                            );
                            let r2 = format!(
                                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            s2.write_all(r2.as_bytes()).await.unwrap();
                        } else {
                            let body = format!("upstream broken {SECRET_TOKEN}");
                            let r2 = format!(
                                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            s2.write_all(r2.as_bytes()).await.unwrap();
                        }
                    }
                }
            });

            let err = tg_client
                .download_file_with_base(&raw_http, &base, "f", 1024)
                .await
                .expect_err("异常响应必须返回错误");
            srv.await.unwrap();

            let TelegramDownloadError::Api(api_err) = err else {
                panic!("模式 {mode} 应返回 Api 错误，实际: {err:?}");
            };
            assert!(
                !api_err.diagnostic().contains(SECRET_TOKEN),
                "模式 {mode} 错误诊断绝不得泄露机器人凭据: {}",
                api_err.diagnostic()
            );
            match expected_check {
                "rejected_400" => assert!(matches!(
                    api_err,
                    TelegramApiError::Rejected { status: 400, .. }
                )),
                "unauth_404" => assert!(matches!(
                    api_err,
                    TelegramApiError::UnauthorizedOrInvalid { status: 404, .. }
                )),
                "rate_429" => assert!(matches!(
                    api_err,
                    TelegramApiError::RateLimited {
                        retry_after: Some(d),
                        ..
                    } if d == Duration::from_secs(9)
                )),
                "retryable" => assert!(matches!(api_err, TelegramApiError::Retryable { .. })),
                _ => unreachable!(),
            }
        }

        // 6. 连接拒绝与流读取中途断开：传输层 reqwest::Error 经 without_url + ImRedactor 后绝不泄露凭据路径
        {
            let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_addr = closed_listener.local_addr().unwrap();
            drop(closed_listener);
            let closed_base = format!("http://{closed_addr}");

            let err = tg_client
                .download_file_with_base(&raw_http, &closed_base, "conn_refused", 1024)
                .await
                .expect_err("已关闭端口应返回传输层可重试错误");
            match err {
                TelegramDownloadError::Api(TelegramApiError::Retryable { diagnostic }) => {
                    assert!(
                        !diagnostic.contains(SECRET_TOKEN),
                        "连接失败诊断不得泄露凭据: {diagnostic}"
                    );
                    assert!(
                        !diagnostic.contains("/getFile"),
                        "without_url 应剥离含凭据的请求路径: {diagnostic}"
                    );
                }
                other => panic!("连接失败应归类为 Retryable，实际: {other:?}"),
            }
        }

        // 7. 非 2xx 错误响应正文读取中途断开（声明 Content-Length 大于实际发送字节并关闭连接）：
        //    必须保留已收到的 404 非重试状态码与 429 的 Retry-After: 17，绝不退化为传输层可重试错误
        for stage in ["get_file", "file_get"] {
            // 7a. 404 截断正文 -> 仍为 UnauthorizedOrInvalid { status: 404, .. }
            {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let srv = tokio::spawn(async move {
                    let (mut s1, _) = listener.accept().await.unwrap();
                    let _ = read_raw_http_head_and_body(&mut s1).await;
                    if stage == "get_file" {
                        let partial =
                            format!(r#"{{"ok":false,"description":"trunc {SECRET_TOKEN}"#);
                        let resp = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                            partial.len() + 200
                        );
                        s1.write_all(resp.as_bytes()).await.unwrap();
                    } else {
                        let json =
                            r#"{"ok":true,"result":{"file_id":"f","file_path":"photos/a.png"}}"#;
                        let r1 = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        s1.write_all(r1.as_bytes()).await.unwrap();
                        drop(s1);

                        let (mut s2, _) = listener.accept().await.unwrap();
                        let _ = read_raw_http_head_and_body(&mut s2).await;
                        let partial =
                            format!(r#"{{"ok":false,"description":"trunc {SECRET_TOKEN}"#);
                        let r2 = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                            partial.len() + 200
                        );
                        s2.write_all(r2.as_bytes()).await.unwrap();
                    }
                });

                let err = tg_client
                    .download_file_with_base(&raw_http, &base, "trunc_404", 1024)
                    .await
                    .expect_err("404 截断响应必须返回错误");
                srv.await.unwrap();
                match err {
                    TelegramDownloadError::Api(TelegramApiError::UnauthorizedOrInvalid {
                        status: 404,
                        diagnostic,
                    }) => {
                        assert!(
                            !diagnostic.contains(SECRET_TOKEN),
                            "阶段 {stage} 404 截断响应诊断不得泄露凭据: {diagnostic}"
                        );
                    }
                    other => panic!(
                        "阶段 {stage} 404 错误正文截断不得退化为 Retryable，应保持 UnauthorizedOrInvalid(404)，实际: {other:?}"
                    ),
                }
            }

            // 7b. 429 带 Retry-After: 17 且截断正文 -> 仍为 RateLimited { retry_after: Some(17s), .. }
            {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let srv = tokio::spawn(async move {
                    let (mut s1, _) = listener.accept().await.unwrap();
                    let _ = read_raw_http_head_and_body(&mut s1).await;
                    if stage == "get_file" {
                        let partial = format!(r#"{{"ok":false,"description":"rate {SECRET_TOKEN}"#);
                        let resp = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                            partial.len() + 200
                        );
                        s1.write_all(resp.as_bytes()).await.unwrap();
                    } else {
                        let json =
                            r#"{"ok":true,"result":{"file_id":"f","file_path":"photos/a.png"}}"#;
                        let r1 = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        s1.write_all(r1.as_bytes()).await.unwrap();
                        drop(s1);

                        let (mut s2, _) = listener.accept().await.unwrap();
                        let _ = read_raw_http_head_and_body(&mut s2).await;
                        let partial = format!(r#"{{"ok":false,"description":"rate {SECRET_TOKEN}"#);
                        let r2 = format!(
                            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                            partial.len() + 200
                        );
                        s2.write_all(r2.as_bytes()).await.unwrap();
                    }
                });

                let err = tg_client
                    .download_file_with_base(&raw_http, &base, "trunc_429", 1024)
                    .await
                    .expect_err("429 截断响应必须返回错误");
                srv.await.unwrap();
                match err {
                    TelegramDownloadError::Api(TelegramApiError::RateLimited {
                        retry_after: Some(wait),
                        diagnostic,
                    }) => {
                        assert_eq!(
                            wait,
                            Duration::from_secs(17),
                            "阶段 {stage} 429 正文截断时必须保留 Retry-After: 17 秒"
                        );
                        assert!(
                            !diagnostic.contains(SECRET_TOKEN),
                            "阶段 {stage} 429 截断响应诊断不得泄露凭据: {diagnostic}"
                        );
                    }
                    other => {
                        panic!("阶段 {stage} 429 错误正文截断不得丢弃 Retry-After，实际: {other:?}")
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn set_my_commands_posts_expected_payload_classifies_errors_and_never_leaks_token() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        const SECRET_TOKEN: &str = "555666:ULTRA_SECRET_MENU_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let commands = crate::telegram::visible_bot_commands();

        // 1. 正常注册：核验请求行、全部可见命令、scope={"type":"all_private_chats"} 且不含 language_code
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (req_line, req_body) = read_raw_http_head_and_body(&mut sock).await;
                let json = r#"{"ok":true,"result":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                (req_line, req_body)
            });

            tg_client
                .set_my_commands_with_base(
                    &raw_http,
                    &base,
                    &commands,
                    TelegramBotCommandScope::AllPrivateChats,
                )
                .await
                .expect("setMyCommands 返回 ok=true 应成功");
            let (req_line, req_body) = srv.await.unwrap();
            assert_eq!(
                req_line,
                format!("POST /bot{SECRET_TOKEN}/setMyCommands HTTP/1.1")
            );
            let parsed: serde_json::Value =
                serde_json::from_slice(&req_body).expect("请求体应为合法 JSON");
            assert_eq!(
                parsed,
                serde_json::json!({
                    "commands": [
                        {"command": "new", "description": "清除当前会话绑定，下一条消息新建会话"},
                        {"command": "cancel", "description": "取消当前绑定会话正在执行的轮次"},
                        {"command": "status", "description": "查看当前绑定会话的状态与设置"},
                        {"command": "usage", "description": "查看当前绑定会话的用量与费用摘要"},
                        {"command": "timezone", "description": "查看或设置时区，例如 /timezone Asia/Shanghai"},
                        {"command": "help", "description": "显示命令说明"}
                    ],
                    "scope": {"type": "all_private_chats"}
                }),
                "setMyCommands 请求体应严格包含 6 条可见命令与 all_private_chats 作用域"
            );
            assert!(
                parsed.get("language_code").is_none(),
                "setMyCommands 请求体不得携带 language_code"
            );
        }

        // 2. 错误状态码、HTTP 200 ok=false 与截断响应分类及零凭据泄露
        let cases = [
            ("http_429_body", {
                let body = format!(
                    r#"{{"ok":false,"error_code":429,"description":"Too Many Requests {SECRET_TOKEN}","parameters":{{"retry_after":11}}}}"#
                );
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 4\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_429_truncated_header", {
                let partial = format!(r#"{{"ok":false,"description":"rate {SECRET_TOKEN}"#);
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                    partial.len() + 200
                )
            }),
            ("http_503", {
                let body = format!("upstream unavailable {SECRET_TOKEN}");
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_400", {
                let body = format!(
                    r#"{{"ok":false,"error_code":400,"description":"Bad Request: BOT_COMMAND_INVALID {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_401", {
                let body = format!(
                    r#"{{"ok":false,"error_code":401,"description":"Unauthorized {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_403", {
                let body = format!(
                    r#"{{"ok":false,"error_code":403,"description":"Forbidden {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_404", {
                let body = format!(
                    r#"{{"ok":false,"error_code":404,"description":"Not Found {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("ok_false_400", {
                let body = format!(
                    r#"{{"ok":false,"error_code":400,"description":"Bad Request {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("ok_false_no_code", {
                let body = format!(r#"{{"ok":false,"description":"transient {SECRET_TOKEN}"}}"#);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
        ];

        for (label, raw_resp) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut sock).await;
                sock.write_all(raw_resp.as_bytes()).await.unwrap();
            });

            let err = tg_client
                .set_my_commands_with_base(
                    &raw_http,
                    &base,
                    &commands,
                    TelegramBotCommandScope::AllPrivateChats,
                )
                .await
                .expect_err("异常响应必须返回错误");
            srv.await.unwrap();

            assert!(
                !err.diagnostic().contains(SECRET_TOKEN),
                "场景 {label} 错误诊断不得泄露凭据: {}",
                err.diagnostic()
            );
            match label {
                "http_429_body" => assert!(matches!(
                    err,
                    TelegramApiError::RateLimited {
                        retry_after: Some(d),
                        ..
                    } if d == Duration::from_secs(11)
                )),
                "http_429_truncated_header" => assert!(matches!(
                    err,
                    TelegramApiError::RateLimited {
                        retry_after: Some(d),
                        ..
                    } if d == Duration::from_secs(17)
                )),
                "http_503" | "ok_false_no_code" => {
                    assert!(matches!(err, TelegramApiError::Retryable { .. }))
                }
                "http_400" | "ok_false_400" => {
                    assert!(matches!(
                        err,
                        TelegramApiError::Rejected { status: 400, .. }
                    ))
                }
                "http_401" => assert!(matches!(
                    err,
                    TelegramApiError::UnauthorizedOrInvalid { status: 401, .. }
                )),
                "http_403" => {
                    assert!(matches!(
                        err,
                        TelegramApiError::Rejected { status: 403, .. }
                    ))
                }
                "http_404" => assert!(matches!(
                    err,
                    TelegramApiError::UnauthorizedOrInvalid { status: 404, .. }
                )),
                _ => unreachable!(),
            }
        }

        // 3. 传输层连接拒绝：经 without_url + ImRedactor 后归类为 Retryable 且不泄露凭据或路径
        {
            let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_addr = closed_listener.local_addr().unwrap();
            drop(closed_listener);
            let closed_base = format!("http://{closed_addr}");

            let err = tg_client
                .set_my_commands_with_base(
                    &raw_http,
                    &closed_base,
                    &commands,
                    TelegramBotCommandScope::AllPrivateChats,
                )
                .await
                .expect_err("已关闭端口应返回传输层可重试错误");
            match err {
                TelegramApiError::Retryable { diagnostic } => {
                    assert!(
                        !diagnostic.contains(SECRET_TOKEN),
                        "连接失败诊断不得泄露凭据: {diagnostic}"
                    );
                    assert!(
                        !diagnostic.contains("/setMyCommands"),
                        "without_url 应剥离含凭据的请求路径: {diagnostic}"
                    );
                }
                other => panic!("连接失败应归类为 Retryable，实际: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn send_chat_action_posts_expected_payload_classifies_errors_and_never_leaks_token() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        const SECRET_TOKEN: &str = "777888:ULTRA_SECRET_TYPING_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let chat = ChatKey::from_platform_id("tg", "42");

        // 0. 非法 ChatKey 在发起 HTTP 请求前即返回 400 Rejected
        let bad_chat = ChatKey::from_platform_id("other", "42");
        let bad_err = tg_client
            .send_chat_action(&bad_chat, TelegramChatAction::Typing)
            .await
            .expect_err("非 Telegram 身份键应直接返回 Rejected");
        assert!(matches!(
            bad_err,
            TelegramApiError::Rejected { status: 400, .. }
        ));

        // 1. 正常发送 typing：核验请求行与 JSON 载荷
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (req_line, req_body) = read_raw_http_head_and_body(&mut sock).await;
                let json = r#"{"ok":true,"result":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                (req_line, req_body)
            });

            tg_client
                .send_chat_action_with_base(&raw_http, &base, &chat, TelegramChatAction::Typing)
                .await
                .expect("sendChatAction 返回 ok=true 应成功");
            let (req_line, req_body) = srv.await.unwrap();
            assert_eq!(
                req_line,
                format!("POST /bot{SECRET_TOKEN}/sendChatAction HTTP/1.1")
            );
            let parsed: serde_json::Value =
                serde_json::from_slice(&req_body).expect("请求体应为合法 JSON");
            assert_eq!(
                parsed,
                serde_json::json!({
                    "chat_id": 42,
                    "action": "typing"
                })
            );
        }

        // 2. 错误状态码、HTTP 200 ok=false 与 429 截断响应分类及零凭据泄露
        let cases = [
            ("http_429_body", {
                let body = format!(
                    r#"{{"ok":false,"error_code":429,"description":"Too Many Requests {SECRET_TOKEN}","parameters":{{"retry_after":9}}}}"#
                );
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_503", {
                let body = format!("unavailable {SECRET_TOKEN}");
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_400", {
                let body = format!(
                    r#"{{"ok":false,"error_code":400,"description":"Bad Request: chat not found {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_403", {
                let body = format!(
                    r#"{{"ok":false,"error_code":403,"description":"Forbidden {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_401", {
                let body = format!(
                    r#"{{"ok":false,"error_code":401,"description":"Unauthorized {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("ok_false_no_code", {
                let body = format!(r#"{{"ok":false,"description":"transient {SECRET_TOKEN}"}}"#);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
        ];

        for (label, raw_resp) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut sock).await;
                sock.write_all(raw_resp.as_bytes()).await.unwrap();
            });

            let err = tg_client
                .send_chat_action_with_base(&raw_http, &base, &chat, TelegramChatAction::Typing)
                .await
                .expect_err("异常响应必须返回错误");
            srv.await.unwrap();
            assert!(
                !err.diagnostic().contains(SECRET_TOKEN),
                "场景 {label} 错误诊断不得泄露凭据: {}",
                err.diagnostic()
            );
            match label {
                "http_429_body" => assert!(matches!(
                    err,
                    TelegramApiError::RateLimited {
                        retry_after: Some(d),
                        ..
                    } if d == Duration::from_secs(9)
                )),
                "http_503" | "ok_false_no_code" => {
                    assert!(matches!(err, TelegramApiError::Retryable { .. }))
                }
                "http_400" => assert!(matches!(
                    err,
                    TelegramApiError::Rejected { status: 400, .. }
                )),
                "http_403" => assert!(matches!(
                    err,
                    TelegramApiError::Rejected { status: 403, .. }
                )),
                "http_401" => assert!(matches!(
                    err,
                    TelegramApiError::UnauthorizedOrInvalid { status: 401, .. }
                )),
                _ => unreachable!(),
            }
        }

        // 3. 传输层连接拒绝：经 without_url + ImRedactor 后不泄露凭据或路径
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let closed_base = format!("http://{closed_addr}");

        let err = tg_client
            .send_chat_action_with_base(&raw_http, &closed_base, &chat, TelegramChatAction::Typing)
            .await
            .expect_err("已关闭端口应返回传输层可重试错误");
        match err {
            TelegramApiError::Retryable { diagnostic } => {
                assert!(
                    !diagnostic.contains(SECRET_TOKEN),
                    "连接失败诊断不得泄露凭据: {diagnostic}"
                );
                assert!(
                    !diagnostic.contains("/sendChatAction"),
                    "without_url 应剥离含凭据的请求路径: {diagnostic}"
                );
            }
            other => panic!("连接失败应归类为 Retryable，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn plain_and_rich_messages_have_exact_wire_payloads() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        const SECRET_TOKEN: &str = "112233:SECRET_RICH_WIRE_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let chat = ChatKey::from_platform_id("tg", "42");

        async fn serve_ok_once() -> (String, tokio::task::JoinHandle<(String, Vec<u8>)>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (req_line, req_body) = read_raw_http_head_and_body(&mut sock).await;
                let json = r#"{"ok":true,"result":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                (req_line, req_body)
            });
            (base, srv)
        }

        for (method, expected) in [
            ("sendMessage", r#"{"chat_id":42,"text":"纯文本"}"#),
            (
                "sendMessageDraft",
                r#"{"chat_id":42,"draft_id":7,"text":"","can_stop":true}"#,
            ),
            (
                "sendRichMessage",
                r#"{"chat_id":42,"rich_message":{"html":"<p>正文</p>"}}"#,
            ),
            (
                "sendRichMessageDraft",
                r#"{"chat_id":42,"draft_id":7,"rich_message":{"html":"<tg-thinking>思考中…</tg-thinking>"},"can_stop":true}"#,
            ),
        ] {
            let (base, srv) = serve_ok_once().await;
            match method {
                "sendMessage" => {
                    tg_client
                        .send_message_with_base(&raw_http, &base, &chat, "纯文本")
                        .await
                }
                "sendMessageDraft" => {
                    tg_client
                        .send_message_draft_with_base(
                            &raw_http,
                            &base,
                            &SendMessageDraftRequest {
                                chat_id: 42,
                                draft_id: 7,
                                text: "",
                                can_stop: true,
                            },
                        )
                        .await
                }
                "sendRichMessage" => {
                    tg_client
                        .send_rich_message_with_base(&raw_http, &base, &chat, "<p>正文</p>")
                        .await
                }
                _ => {
                    tg_client
                        .send_rich_message_draft_with_base(
                            &raw_http,
                            &base,
                            &chat,
                            7,
                            "<tg-thinking>思考中…</tg-thinking>",
                            true,
                        )
                        .await
                }
            }
            .unwrap();
            let (req_line, req_body) = srv.await.unwrap();
            assert_eq!(
                req_line,
                format!("POST /bot{SECRET_TOKEN}/{method} HTTP/1.1")
            );
            assert_eq!(String::from_utf8(req_body).unwrap(), expected);
        }
    }

    #[derive(Clone, Default)]
    struct TestLogBuffer(std::sync::Arc<StdMutex<String>>);

    struct TestLogWriter(std::sync::Arc<StdMutex<String>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogBuffer {
        type Writer = TestLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            TestLogWriter(std::sync::Arc::clone(&self.0))
        }
    }

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl TestLogBuffer {
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(self.clone())
                .finish();
            tracing::subscriber::set_default(subscriber)
        }

        fn take(&self) -> String {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn send_message_treats_2xx_truncated_body_as_delivered_and_preserves_error_classification()
     {
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        const SECRET_TOKEN: &str = "444555:ULTRA_SECRET_SEND_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let chat = ChatKey::from_platform_id("tg", "42");
        let logs = TestLogBuffer::default();
        let _guard = logs.install();

        // 1. 两种消息接口在 200 读体中断后均视为已送达，重置客户端并记录脱敏告警。
        for rich in [false, true] {
            *tg_client.client.lock().await = Some(raw_http.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (req_line, req_body) = read_raw_http_head_and_body(&mut sock).await;
                let partial = format!(r#"{{"ok":true,"result":{{"text":"{SECRET_TOKEN}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                    partial.len() + 200
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                (req_line, req_body)
            });

            if rich {
                tg_client
                    .send_rich_message_with_base(&raw_http, &base, &chat, "<p>晚安</p>")
                    .await
            } else {
                tg_client
                    .send_message_with_base(&raw_http, &base, &chat, "晚安")
                    .await
            }
            .expect("消息发送收到 200 响应头后读体中断应视为已送达");
            let (req_line, req_body) = srv.await.unwrap();
            assert_eq!(
                req_line,
                format!(
                    "POST /bot{SECRET_TOKEN}/{} HTTP/1.1",
                    if rich {
                        "sendRichMessage"
                    } else {
                        "sendMessage"
                    }
                )
            );
            let parsed: serde_json::Value = serde_json::from_slice(&req_body).unwrap();
            assert_eq!(
                parsed,
                if rich {
                    serde_json::json!({"chat_id":42,"rich_message":{"html":"<p>晚安</p>"}})
                } else {
                    serde_json::json!({"chat_id":42,"text":"晚安"})
                }
            );
            assert!(
                tg_client.client.lock().await.is_none(),
                "200 读体中断后应失效缓存客户端以重建连接"
            );
            let log_text = logs.take();
            assert!(
                log_text.contains("读取响应体中断"),
                "200 读体中断应记录 WARN 日志，实际：{log_text}"
            );
            assert!(
                !log_text.contains(SECRET_TOKEN)
                    && !log_text.contains("/sendMessage")
                    && !log_text.contains("/sendRichMessage"),
                "200 读体中断日志不得泄露凭据或请求路径：{log_text}"
            );
        }

        // 2. 200 OK 但响应体 JSON 被截断/非法：同样视为已送达并记录脱敏 WARN，不重发
        {
            *tg_client.client.lock().await = Some(raw_http.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut sock).await;
                let partial = format!(r#"{{"ok":true,"result":{{"text":"{SECRET_TOKEN}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                    partial.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });

            tg_client
                .send_message_with_base(&raw_http, &base, &chat, "晚安")
                .await
                .expect("sendMessage 收到 200 响应头但 JSON 不完整应视为已送达不再重发");
            srv.await.unwrap();
            assert!(
                tg_client.client.lock().await.is_none(),
                "200 JSON 不完整后应失效缓存客户端"
            );
            let log_text = logs.take();
            assert!(
                log_text.contains("JSON 不完整"),
                "200 JSON 不完整应记录 WARN 日志，实际：{log_text}"
            );
            assert!(
                !log_text.contains(SECRET_TOKEN),
                "200 JSON 不完整日志不得泄露凭据：{log_text}"
            );
        }

        // 3. 200 OK 且明确返回 ok=false，或非 2xx 错误：仍按原规则分类且零凭据泄露
        for (label, raw_resp) in [
            ("ok_false_400", {
                let body = format!(
                    r#"{{"ok":false,"error_code":400,"description":"Bad Request {SECRET_TOKEN}"}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("ok_false_no_code", {
                let body = format!(r#"{{"ok":false,"description":"transient {SECRET_TOKEN}"}}"#);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
            ("http_503", {
                let body = format!("upstream unavailable {SECRET_TOKEN}");
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut sock).await;
                sock.write_all(raw_resp.as_bytes()).await.unwrap();
            });

            let err = tg_client
                .send_message_with_base(&raw_http, &base, &chat, "晚安")
                .await
                .expect_err("明确错误响应不得误判为已送达");
            srv.await.unwrap();
            assert!(
                !err.diagnostic().contains(SECRET_TOKEN),
                "场景 {label} 错误诊断不得泄露凭据: {}",
                err.diagnostic()
            );
            match label {
                "ok_false_400" => assert!(matches!(
                    err,
                    TelegramApiError::Rejected { status: 400, .. }
                )),
                "ok_false_no_code" | "http_503" => {
                    assert!(matches!(err, TelegramApiError::Retryable { .. }))
                }
                _ => unreachable!(),
            }
        }

        // 4. 幂等接口 setMyCommands 遇 200 读体中断仍保持严格重试（不放宽非 sendMessage 路径）
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_raw_http_head_and_body(&mut sock).await;
                let partial = r#"{"ok":true"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                    partial.len() + 200
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });

            let err = tg_client
                .set_my_commands_with_base(
                    &raw_http,
                    &base,
                    &crate::telegram::visible_bot_commands(),
                    TelegramBotCommandScope::AllPrivateChats,
                )
                .await
                .expect_err("setMyCommands 200 读体中断应仍返回 Retryable");
            srv.await.unwrap();
            assert!(matches!(err, TelegramApiError::Retryable { .. }));
        }
    }

    #[tokio::test]
    async fn protocol_nack_retry_logs_refused_stream_and_does_not_retry_internal_error() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        const SECRET_TOKEN: &str = "999000:ULTRA_SECRET_H2_TOKEN";
        let token = ImToken::parse(SECRET_TOKEN).unwrap();
        let redactor = ImRedactor::new([token.clone()]);
        let tg_client = TelegramHttpClient::new(token, Vec::new(), redactor);
        let chat = ChatKey::from_platform_id("tg", "7");
        let logs = TestLogBuffer::default();
        let _guard = logs.install();

        // 1. 服务端首条流返回 REFUSED_STREAM（明确未处理）：协议层自动重发成功并留脱敏 WARN 日志
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(AtomicUsize::new(0));
            let seen_srv = Arc::clone(&seen);
            let srv = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let mut conn = h2::server::handshake(sock).await.unwrap();
                while let Some(stream) = conn.accept().await {
                    let (_req, mut respond) = stream.unwrap();
                    let n = seen_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        respond.send_reset(h2::Reason::REFUSED_STREAM);
                    } else {
                        let resp = http::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(())
                            .unwrap();
                        let mut send = respond.send_response(resp, false).unwrap();
                        send.send_data(bytes::Bytes::from_static(br#"{"ok":true}"#), true)
                            .unwrap();
                    }
                }
            });

            let h2_http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .http2_prior_knowledge()
                .retry(protocol_nack_retry("127.0.0.1"))
                .build()
                .unwrap();

            tg_client
                .send_message_with_base(&h2_http, &base, &chat, "重试测试")
                .await
                .expect("REFUSED_STREAM 应由协议层重发并成功");
            assert_eq!(
                seen.load(Ordering::SeqCst),
                2,
                "REFUSED_STREAM 应触发 1 次协议层重发（共 2 次流）"
            );
            let log_text = logs.take();
            assert!(
                log_text.contains("REFUSED_STREAM") && log_text.contains("协议层自动重发"),
                "协议层重发应记录包含 REFUSED_STREAM 的 WARN 日志，实际：{log_text}"
            );
            assert!(
                !log_text.contains(SECRET_TOKEN)
                    && !log_text.contains("/sendMessage")
                    && !log_text.contains("/sendRichMessage"),
                "协议层重发日志不得泄露凭据或请求路径：{log_text}"
            );
            drop(h2_http);
            let _ = srv.await;
        }

        // 2. 服务端返回 INTERNAL_ERROR（无法确认未处理）：协议层绝不静默重发
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(AtomicUsize::new(0));
            let seen_srv = Arc::clone(&seen);
            let srv = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let mut conn = h2::server::handshake(sock).await.unwrap();
                while let Some(stream) = conn.accept().await {
                    let (_req, mut respond) = stream.unwrap();
                    seen_srv.fetch_add(1, Ordering::SeqCst);
                    respond.send_reset(h2::Reason::INTERNAL_ERROR);
                }
            });

            let h2_http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .http2_prior_knowledge()
                .retry(protocol_nack_retry("127.0.0.1"))
                .build()
                .unwrap();

            let err = tg_client
                .send_message_with_base(&h2_http, &base, &chat, "不重发测试")
                .await
                .expect_err("INTERNAL_ERROR 不应由协议层静默重发成功");
            assert!(matches!(err, TelegramApiError::Retryable { .. }));
            assert!(
                !err.diagnostic().contains(SECRET_TOKEN),
                "INTERNAL_ERROR 诊断不得泄露凭据：{}",
                err.diagnostic()
            );
            assert_eq!(
                seen.load(Ordering::SeqCst),
                1,
                "INTERNAL_ERROR 不得触发协议层静默重发"
            );
            let log_text = logs.take();
            assert!(
                !log_text.contains("协议层自动重发"),
                "INTERNAL_ERROR 不应记录协议层重发日志，实际：{log_text}"
            );
            drop(h2_http);
            let _ = srv.await;
        }
    }
}
