// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 每次请求重读 provider 与凭据，Turn 句柄封装地址固定和连接复用。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::auth::{AuthError, AuthStore, ChatgptAuth, Credentials, VertexAuth};
use crate::client::{self, RequestEndpoint, TurnClient};
use crate::provider::{Auth, Provider, config::ProviderRegistry};
use crate::reasoning::{ReasoningCapabilities, ReasoningPlan};
use crate::{ChatRequest, LlmError, LlmStream, ModelTarget, ProviderId, StreamControl};

mod cost;

struct Configuration {
    directory: PathBuf,
    roots: Vec<reqwest::Certificate>,
    roots_der: Vec<Vec<u8>>,
    chatgpt_auth: ChatgptAuth,
    vertex_auth: VertexAuth,
    #[cfg(test)]
    metadata_url: Option<String>,
}

impl Configuration {
    /// 选根之后是否还有可用的根证书；网关各处的“没有可用的根证书”都由这里判定。
    fn has_usable_roots(&self) -> bool {
        !self.roots_der.is_empty()
    }
}

/// 持有配置目录与给定的 TLS 根，按 Turn 创建连接句柄。
pub struct RequestGateway {
    configuration: Arc<Configuration>,
}

/// 没有可用根证书时对 https 端点的拒绝说明；http 端点不受影响。
const NO_USABLE_TLS_ROOTS: &str = "no usable TLS root certificates: https provider endpoints are rejected, http endpoints are allowed";

impl RequestGateway {
    /// 选根之后集合为空也照常构造：此时记为“没有可用的根证书”，只拒绝依赖 TLS 的请求。
    pub fn new(config_dir: PathBuf, roots_der: Vec<Vec<u8>>) -> Result<Self, LlmError> {
        let (roots_der, roots) = client::load_bounded_roots(roots_der);
        let chatgpt_auth = ChatgptAuth::new(AuthStore::new(config_dir.clone()), roots.clone());
        let vertex_auth = VertexAuth::new(AuthStore::new(config_dir.clone()), roots.clone());
        Ok(Self {
            configuration: Arc::new(Configuration {
                directory: config_dir,
                roots,
                roots_der,
                chatgpt_auth,
                vertex_auth,
                #[cfg(test)]
                metadata_url: None,
            }),
        })
    }

    /// 选根之后是否还有可用的根证书（元数据刷新据此拒绝；`GatewayTurn::resolve` 用同一判定）。
    pub fn has_usable_tls_roots(&self) -> bool {
        self.configuration.has_usable_roots()
    }

    /// 返回网关启动时经筛选保留的信任根 DER，供 provider 请求与元数据刷新使用。
    pub fn tls_roots_der(&self) -> &[Vec<u8>] {
        &self.configuration.roots_der
    }

    pub fn auth_store(&self) -> AuthStore {
        AuthStore::new(self.configuration.directory.clone())
    }

    /// 后台凭据命令与所有 Turn 共用同一个 SIWC 生命周期。
    pub fn chatgpt_auth(&self) -> ChatgptAuth {
        self.configuration.chatgpt_auth.clone()
    }

    /// 后台凭据命令与所有 Turn 共用同一个 Vertex OAuth 生命周期。
    pub fn vertex_auth(&self) -> VertexAuth {
        self.configuration.vertex_auth.clone()
    }

    /// 仅从本地读取登录与缓存状态，不使用或刷新 token。
    pub fn chatgpt_catalog_state(
        &self,
    ) -> Result<crate::ChatgptCatalogState, crate::MetadataError> {
        crate::metadata::chatgpt::state(&self.configuration.directory)
    }

    pub async fn refresh_chatgpt_models(
        &self,
        cancel: Arc<crate::MetadataRefreshControl>,
    ) -> Result<usize, crate::MetadataError> {
        if !self.has_usable_tls_roots() {
            return Err(crate::MetadataError::Configuration(
                "no usable TLS root certificates".into(),
            ));
        }
        crate::metadata::chatgpt::refresh(
            &self.configuration.directory,
            &self.configuration.chatgpt_auth,
            &self.configuration.roots_der,
            cancel,
        )
        .await
    }

    /// 刷新只读取当前注册表，固定使用正式元数据源与启动时的信任根。
    pub async fn refresh_metadata(
        &self,
        cancel: Arc<crate::MetadataRefreshControl>,
    ) -> Result<(), crate::MetadataError> {
        if !self.has_usable_tls_roots() {
            return Err(crate::MetadataError::Configuration(
                "no usable TLS root certificates".into(),
            ));
        }
        let directory = self.configuration.directory.clone();
        let registry = tokio::task::spawn_blocking(move || {
            ProviderRegistry::load(directory.join("providers.toml"))
                .map_err(|error| crate::MetadataError::Configuration(error.to_string()))
        })
        .await??;
        let metadata_url = crate::MODELS_URL;
        #[cfg(test)]
        let metadata_url = self
            .configuration
            .metadata_url
            .as_deref()
            .unwrap_or(metadata_url);
        crate::metadata::fetch::refresh_cancellable(
            &self.configuration.directory,
            &registry,
            metadata_url,
            &self.configuration.roots_der,
            cancel,
        )
        .await
    }

    #[cfg(test)]
    fn with_metadata_url(mut self, url: String) -> Self {
        Arc::get_mut(&mut self.configuration)
            .expect("unshared test gateway")
            .metadata_url = Some(url);
        self
    }

    #[cfg(test)]
    fn with_vertex_auth(mut self, vertex_auth: VertexAuth) -> Self {
        Arc::get_mut(&mut self.configuration)
            .expect("测试网关尚未共享")
            .vertex_auth = vertex_auth;
        self
    }

    /// 新句柄独占一轮的连接缓存；网关本身不跨 Turn 保存 client。
    pub fn open_turn(&self) -> GatewayTurn {
        GatewayTurn {
            configuration: self.configuration.clone(),
            clients: Mutex::default(),
        }
    }
}

/// 准入与每次请求前共用的单次配置准备错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareError {
    ProviderNotFound {
        provider: ProviderId,
        providers_path: PathBuf,
        available: Vec<ProviderId>,
    },
    Unavailable {
        model: crate::ModelRef,
        availability: crate::Availability,
        providers_path: PathBuf,
    },
    UnsupportedEffort {
        model: crate::ModelRef,
        effort: lattice_conversation::Effort,
    },
    Configuration {
        message: String,
    },
}

impl PrepareError {
    fn detail(&self) -> String {
        match self {
            Self::ProviderNotFound {
                provider,
                providers_path,
                available,
            } => unregistered_provider_message(provider.as_str(), providers_path, available),
            Self::Unavailable {
                model,
                availability,
                providers_path,
            } => availability
                .diagnostic(model.provider().as_str(), providers_path)
                .unwrap_or_else(|| format!("model {model} is unavailable")),
            Self::UnsupportedEffort { model, effort } => format!(
                "model {model} does not support reasoning effort {effort} with its current metadata and features"
            ),
            Self::Configuration { message } => message.clone(),
        }
    }
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "configuration error: {}", self.detail())
    }
}

impl std::error::Error for PrepareError {}

impl From<PrepareError> for LlmError {
    fn from(error: PrepareError) -> Self {
        Self::Config {
            message: error.detail(),
        }
    }
}

/// provider 与 base_url 共同区分连接，凭据始终放在单次请求中。
pub struct GatewayTurn {
    configuration: Arc<Configuration>,
    clients: Mutex<BTreeMap<(ProviderId, String), Arc<TurnClient>>>,
}

impl GatewayTurn {
    pub fn auth_store(&self) -> AuthStore {
        AuthStore::new(self.configuration.directory.clone())
    }

    /// 对注册表、凭据、元数据各最多读取一次，按顺序完成 provider 查找、模型层可用性判定、
    /// TLS 根检查与档位选择，并构造本次请求的解析句柄。
    pub async fn prepare(
        &self,
        model: &crate::ModelRef,
        policy: crate::EffortPolicy,
    ) -> Result<ResolvedRequest, PrepareError> {
        let directory = self.configuration.directory.clone();
        let has_usable_roots = self.configuration.has_usable_roots();
        let model = model.clone();
        let PreparedProvider {
            provider,
            credentials,
            target,
            output_limit,
            input,
            model_reasoning,
            reasoning,
        } = tokio::task::spawn_blocking(move || {
            prepare_provider(directory, has_usable_roots, &model, policy)
        })
        .await
        .map_err(|_| PrepareError::Configuration {
            message: "provider configuration task failed".into(),
        })??;
        let client = self
            .clients
            .lock()
            .unwrap()
            .entry((provider.id.clone(), provider.base_url.clone()))
            .or_default()
            .clone();
        Ok(ResolvedRequest {
            configuration: self.configuration.clone(),
            provider,
            credentials: Arc::new(credentials),
            client,
            target,
            output_limit,
            input,
            model_reasoning,
            reasoning,
        })
    }

    /// 每次请求前使用同一判定与严格策略重读当前配置与凭据。
    pub async fn resolve(&self, target: &ModelTarget) -> Result<ResolvedRequest, LlmError> {
        self.prepare(&target.model, crate::EffortPolicy::Strict(target.effort))
            .await
            .map_err(Into::into)
    }

    #[cfg(test)]
    async fn stream_chat(
        &self,
        request: ChatRequest,
        control: StreamControl,
    ) -> Result<LlmStream, LlmError> {
        self.resolve(&request.target)
            .await?
            .stream_chat(request, Arc::new(crate::NoImages), control)
            .await
    }
}

/// 一次请求的解析结果；连接材料与秘密始终封装在网关中。
pub struct ResolvedRequest {
    configuration: Arc<Configuration>,
    provider: Provider,
    credentials: Arc<Credentials>,
    client: Arc<TurnClient>,
    target: ModelTarget,
    output_limit: Option<u64>,
    input: Option<Vec<lattice_conversation::InputModality>>,
    model_reasoning: Option<bool>,
    reasoning: Option<ReasoningPlan>,
}

impl ResolvedRequest {
    pub fn target(&self) -> &ModelTarget {
        &self.target
    }

    pub fn origin(&self) -> lattice_conversation::ReplayOrigin {
        lattice_conversation::ReplayOrigin {
            protocol: self.provider.protocol,
            provider_id: self.provider.id.clone(),
        }
    }

    pub fn protocol(&self) -> crate::protocol::Protocol {
        self.provider.protocol
    }

    fn features(&self) -> crate::protocol::Features {
        self.provider
            .models
            .get(self.target.model.model())
            .map_or(self.provider.features, |model| model.features)
    }

    fn prepare_body(
        &self,
        request: &ChatRequest,
    ) -> Result<(crate::protocol::encoding::RequestBody, usize), LlmError> {
        if request.target != self.target || request.client_request_id.is_none() {
            return Err(configuration_error(
                "resolved request requires its original target and a SessionId",
            ));
        }
        if client::request_has_user_images(request)
            && let Some(modalities) = &self.input
            && !modalities.contains(&lattice_conversation::InputModality::Image)
        {
            return Err(LlmError::UnsupportedInput {
                message: format!(
                    "模型 {} 不支持图片输入；请改用支持图片的模型，或执行 lattice session context-op 移出/替换历史图片，或执行 lattice session rewind 退回不含图片的节点",
                    self.target.model
                ),
            });
        }
        let body = client::build_protocol_request_body(
            self.provider.protocol,
            request,
            self.output_limit,
            self.model_reasoning,
            self.features(),
            self.reasoning,
            &self.origin(),
        )?;
        let len = crate::protocol::encoding::encoded_len(&body)?;
        if len > crate::protocol::encoding::MAX_MODEL_REQUEST_BYTES {
            return Err(LlmError::RequestBudgetExceeded {
                message: "编码后的模型请求超过 LATTICE 本地请求体预算（32 MiB），请减少图片，或执行 lattice session context-op 精简历史内容与图片、lattice session rewind 退回较早节点或新建会话"
                    .into(),
            });
        }
        Ok((body, len))
    }

    /// 执行模型输入能力与本地请求体预算两项检查，返回编码后的整包请求体字节数，供调用方在准入与每步发送前使用。
    pub fn check_request(&self, request: &ChatRequest) -> Result<usize, LlmError> {
        let (_, len) = self.prepare_body(request)?;
        Ok(len)
    }

    /// 发送沿用解析时取得的配置；调用方不能替换模型或省去 SessionId。
    pub async fn stream_chat(
        &self,
        request: ChatRequest,
        images: Arc<dyn crate::ImageSource>,
        control: StreamControl,
    ) -> Result<LlmStream, LlmError> {
        let (body, expected_len) = self.prepare_body(&request)?;
        let input = client::dispatch(
            body,
            expected_len,
            request.client_request_id.as_deref(),
            RequestEndpoint {
                provider: &self.provider.id,
                model: self.target.model.model(),
                base_url: &self.provider.base_url,
                quota_project: self.provider.quota_project.as_deref(),
                protocol: self.provider.protocol,
                auth: self.provider.auth,
                credentials: self.credentials.clone(),
                chatgpt_auth: &self.configuration.chatgpt_auth,
                vertex_auth: &self.configuration.vertex_auth,
                roots: &self.configuration.roots,
                client: self.client.clone(),
            },
            images,
            control,
        )
        .await?;
        Ok(cost::with_estimated_cost(
            input,
            self.configuration.directory.clone(),
            self.target.clone(),
        ))
    }
}

/// 没有可用根证书时只放行能解析且 scheme 为 http 的端点，其余一律按配置错误拒绝（失败即关闭）。
///
/// provider 载入时已用 `net_guard::validate_base_url_static` 校验 `base_url`（能解析、只允许
/// http/https），按现有代码路径这里不会遇到无法解析的地址；仍按失败即关闭处理，避免日后载入
/// 规则变化时把无法解析的地址当成 http 放行。
fn require_endpoint_without_tls_roots(base_url: &str) -> Result<(), PrepareError> {
    match url::Url::parse(base_url) {
        Ok(url) if url.scheme() == "http" => Ok(()),
        Ok(_) => Err(PrepareError::Configuration {
            message: NO_USABLE_TLS_ROOTS.into(),
        }),
        Err(error) => Err(PrepareError::Configuration {
            message: format!("invalid provider endpoint URL ({error}); {NO_USABLE_TLS_ROOTS}"),
        }),
    }
}

pub(crate) fn configuration_error(message: impl std::fmt::Display) -> LlmError {
    LlmError::Config {
        message: message.to_string(),
    }
}

pub(crate) fn load_configuration(
    directory: &Path,
) -> Result<(ProviderRegistry, Result<Credentials, AuthError>), LlmError> {
    let credentials = AuthStore::new(directory.to_owned()).load();
    let registry =
        ProviderRegistry::load(directory.join("providers.toml")).map_err(configuration_error)?;
    Ok((registry, credentials))
}

struct PreparedProvider {
    provider: Provider,
    credentials: Credentials,
    target: ModelTarget,
    output_limit: Option<u64>,
    input: Option<Vec<lattice_conversation::InputModality>>,
    model_reasoning: Option<bool>,
    reasoning: Option<ReasoningPlan>,
}

fn prepare_provider(
    directory: PathBuf,
    has_usable_roots: bool,
    model: &crate::ModelRef,
    policy: crate::EffortPolicy,
) -> Result<PreparedProvider, PrepareError> {
    let providers_path = directory.join("providers.toml");
    let credentials = AuthStore::new(directory.clone()).load();
    let registry =
        ProviderRegistry::load(&providers_path).map_err(|error| PrepareError::Configuration {
            message: error.to_string(),
        })?;
    let id = model.provider().as_str();
    let model_id = model.model().as_str();
    let mut provider = registry
        .get(id)
        .cloned()
        .ok_or_else(|| PrepareError::ProviderNotFound {
            provider: model.provider().clone(),
            providers_path: providers_path.clone(),
            available: registry
                .iter()
                .map(|provider| provider.id.clone())
                .collect(),
        })?;
    let (availability, loaded_model) =
        crate::availability::model_availability(&provider, credentials.as_ref(), || {
            let models = crate::metadata::Metadata::load(&directory).merge(&provider);
            let model_meta = models.get(model_id);
            let limits = model_meta.and_then(|entry| entry.limit.as_ref());
            let output_limit = limits.and_then(|limit| limit.output);
            let input = model_meta.and_then(crate::metadata::Model::input_modalities);
            let model_reasoning = model_meta.and_then(|entry| entry.reasoning);
            let features = provider
                .models
                .get(model_id)
                .map_or(provider.features, |entry| entry.features);
            let capabilities = ReasoningCapabilities::new(id, model_id, model_meta, features)?;
            Ok((output_limit, input, model_reasoning, capabilities))
        });
    if availability != crate::Availability::Ready {
        return Err(PrepareError::Unavailable {
            model: model.clone(),
            availability,
            providers_path,
        });
    }
    if provider.auth == Auth::OauthVertex {
        let (project, location, quota_project) = credentials
            .as_ref()
            .expect("就绪的 Vertex 必然持有合法凭据")
            .vertex_endpoint()
            .expect("就绪的 Vertex 必然持有已校验的项目与区域");
        provider.base_url = crate::provider::vertex_base_url(project, location);
        provider.quota_project = quota_project.map(str::to_owned);
    }
    // 没有可用根证书时 https 端点按配置错误拒绝，不回退平台根；http 端点照常。
    if !has_usable_roots {
        require_endpoint_without_tls_roots(&provider.base_url)?;
    }
    let (output_limit, input, model_reasoning, capabilities) =
        loaded_model.expect("ready model availability yields loaded model configuration");
    let supported = capabilities.supported_efforts();
    let effort = crate::reasoning::select_effort(&policy, &supported).map_err(|effort| {
        PrepareError::UnsupportedEffort {
            model: model.clone(),
            effort,
        }
    })?;
    let reasoning = effort.map(|effort| {
        capabilities
            .select(effort)
            .expect("supported effort has reasoning plan")
    });
    let credentials = match credentials {
        Ok(credentials) => credentials,
        Err(_) if provider.auth == Auth::None => Credentials::default(),
        Err(_) => unreachable!("unavailable provider was already rejected"),
    };
    Ok(PreparedProvider {
        provider,
        credentials,
        target: ModelTarget {
            model: model.clone(),
            effort,
        },
        output_limit,
        input,
        model_reasoning,
        reasoning,
    })
}

fn unregistered_provider_message<'a>(
    id: &str,
    providers_path: &Path,
    available: impl IntoIterator<Item = &'a ProviderId>,
) -> String {
    let available = available
        .into_iter()
        .map(ProviderId::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "provider {id:?} is not registered; add [providers.{id}] with required `protocol` and `base_url` in {} (available providers: {available})",
        providers_path.display()
    )
}

pub(crate) fn missing_provider_error(
    registry: &ProviderRegistry,
    id: &str,
    providers_path: &Path,
) -> LlmError {
    configuration_error(unregistered_provider_message(
        id,
        providers_path,
        registry.iter().map(|provider| &provider.id),
    ))
}

#[cfg(test)]
mod tests;
