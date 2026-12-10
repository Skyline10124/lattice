// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 后台边界的模型查询与模型/凭据展示类型逐字段转换。
//!
//! 所有枚举采用无通配符的穷尽 `match`，所有结构体先完整解构再逐字段构造，
//! 不经 JSON 往返，也不重新计算可用性、价格、档位或告警。

pub(super) fn model_query(
    query: &lattice_ipc::ModelCandidateQuery,
) -> lattice_llm::ModelCandidateQuery {
    match query {
        lattice_ipc::ModelCandidateQuery::List {
            provider,
            ready_only,
        } => lattice_llm::ModelCandidateQuery::List {
            provider: provider.clone(),
            ready_only: *ready_only,
        },
        lattice_ipc::ModelCandidateQuery::Target(target) => {
            lattice_llm::ModelCandidateQuery::Target(target.clone())
        }
    }
}

pub(super) fn model_candidates(
    candidates: lattice_llm::ModelCandidates,
) -> lattice_ipc::ModelCandidates {
    let lattice_llm::ModelCandidates { models, warnings } = candidates;
    lattice_ipc::ModelCandidates {
        models: models.into_iter().map(model_candidate).collect(),
        warnings: warnings.into_iter().map(model_warning).collect(),
    }
}

fn model_candidate(candidate: lattice_llm::ModelCandidate) -> lattice_ipc::ModelCandidate {
    let lattice_llm::ModelCandidate {
        provider,
        model,
        name,
        context,
        output,
        input,
        supported_efforts,
        cost,
        availability: status,
    } = candidate;
    lattice_ipc::ModelCandidate {
        provider,
        model,
        name,
        context,
        output,
        input,
        supported_efforts,
        cost: cost.map(model_price),
        availability: availability(status),
    }
}

fn model_price(price: lattice_llm::ModelPrice) -> lattice_ipc::ModelPrice {
    let lattice_llm::ModelPrice {
        input,
        output,
        cache_read,
        cache_write,
    } = price;
    lattice_ipc::ModelPrice {
        input,
        output,
        cache_read,
        cache_write,
    }
}

fn model_warning(warning: lattice_llm::ModelWarning) -> lattice_ipc::ModelWarning {
    let lattice_llm::ModelWarning { provider, message } = warning;
    lattice_ipc::ModelWarning { provider, message }
}

pub(super) fn availability(value: lattice_llm::Availability) -> lattice_ipc::Availability {
    match value {
        lattice_llm::Availability::Ready => lattice_ipc::Availability::Ready,
        lattice_llm::Availability::Unconfigured { requirement } => {
            lattice_ipc::Availability::Unconfigured {
                requirement: configuration_requirement(requirement),
            }
        }
        lattice_llm::Availability::Invalid { reason } => {
            lattice_ipc::Availability::Invalid { reason }
        }
    }
}

pub(super) fn configuration_requirement(
    value: lattice_llm::ConfigurationRequirement,
) -> lattice_ipc::ConfigurationRequirement {
    match value {
        lattice_llm::ConfigurationRequirement::Declaration => {
            lattice_ipc::ConfigurationRequirement::Declaration
        }
        lattice_llm::ConfigurationRequirement::ApiKey => {
            lattice_ipc::ConfigurationRequirement::ApiKey
        }
        lattice_llm::ConfigurationRequirement::ChatgptLogin => {
            lattice_ipc::ConfigurationRequirement::ChatgptLogin
        }
        lattice_llm::ConfigurationRequirement::VertexClient => {
            lattice_ipc::ConfigurationRequirement::VertexClient
        }
        lattice_llm::ConfigurationRequirement::VertexLogin => {
            lattice_ipc::ConfigurationRequirement::VertexLogin
        }
    }
}

pub(super) fn auth_status(status: lattice_llm::auth::AuthStatus) -> lattice_ipc::AuthStatus {
    let lattice_llm::auth::AuthStatus {
        providers_path,
        providers,
        error,
    } = status;
    let providers = providers
        .into_iter()
        .map(|provider| provider_auth_status(&providers_path, provider))
        .collect();
    lattice_ipc::AuthStatus {
        providers_path,
        providers,
        error,
    }
}

pub(super) fn provider_auth_status(
    providers_path: &std::path::Path,
    status: lattice_llm::auth::ProviderAuthStatus,
) -> lattice_ipc::ProviderAuthStatus {
    let lattice_llm::auth::ProviderAuthStatus {
        provider,
        availability: status_availability,
        email,
        expires_at,
    } = status;
    let diagnostic = status_availability.diagnostic(&provider, providers_path);
    lattice_ipc::ProviderAuthStatus {
        provider,
        availability: availability(status_availability),
        email,
        expires_at,
        diagnostic,
    }
}

pub(super) fn revocation_status(
    status: lattice_llm::auth::RevocationStatus,
) -> lattice_ipc::RevocationStatus {
    match status {
        lattice_llm::auth::RevocationStatus::Confirmed => lattice_ipc::RevocationStatus::Confirmed,
        lattice_llm::auth::RevocationStatus::Unconfirmed => {
            lattice_ipc::RevocationStatus::Unconfirmed
        }
        lattice_llm::auth::RevocationStatus::NotNeeded => lattice_ipc::RevocationStatus::NotNeeded,
    }
}

pub(crate) fn store_format(
    value: lattice_session::store::StoreFormatStatus,
) -> lattice_ipc::StoreFormatStatus {
    use lattice_ipc::StoreFormatStatus as W;
    use lattice_session::store::StoreFormatStatus as S;
    match value {
        S::NotInitialized => W::NotInitialized,
        S::Current { version } => W::Current { version },
        S::UpgradeAvailable(plan) => W::UpgradeAvailable {
            plan: upgrade_plan(plan),
        },
        S::BackupExists(plan) => W::BackupExists {
            plan: upgrade_plan(plan),
        },
        S::HardCut(info) => W::HardCut {
            info: hard_cut(info),
        },
        S::NoMigrationPath(info) => W::NoMigrationPath {
            info: no_migration_path(info),
        },
    }
}

fn upgrade_plan(value: lattice_session::store::UpgradePlan) -> lattice_ipc::StoreUpgradePlan {
    let lattice_session::store::UpgradePlan {
        from_version,
        to_version,
        backup_path,
        old_backups,
    } = value;
    lattice_ipc::StoreUpgradePlan {
        from_version,
        to_version,
        backup_path,
        old_backups,
    }
}

pub(crate) fn hard_cut(
    value: lattice_session::store::HardCutInfo,
) -> lattice_ipc::StoreHardCutInfo {
    let lattice_session::store::HardCutInfo {
        from_version,
        to_version,
        cut_version,
        reason,
    } = value;
    lattice_ipc::StoreHardCutInfo {
        from_version,
        to_version,
        cut_version,
        reason: reason.into(),
    }
}

pub(crate) fn no_migration_path(
    value: lattice_session::store::NoMigrationPathInfo,
) -> lattice_ipc::StoreNoMigrationPathInfo {
    let lattice_session::store::NoMigrationPathInfo {
        found_version,
        supported_version,
        reason,
    } = value;
    let reason = match reason {
        lattice_session::store::NoMigrationReason::BelowRetentionFloor { min_version } => {
            lattice_ipc::StoreNoMigrationReason::BelowRetentionFloor { min_version }
        }
        lattice_session::store::NoMigrationReason::NewerThanSupported => {
            lattice_ipc::StoreNoMigrationReason::NewerThanSupported
        }
    };
    lattice_ipc::StoreNoMigrationPathInfo {
        found_version,
        supported_version,
        reason,
    }
}

pub(crate) fn upgrade_report(
    value: lattice_session::store::UpgradeReport,
) -> lattice_ipc::StoreUpgradeReport {
    let lattice_session::store::UpgradeReport {
        from_version,
        to_version,
        backup_path,
        removed_old_backups,
        cleanup_warnings,
    } = value;
    let cleanup_warnings = cleanup_warnings
        .into_iter()
        .map(|warning| {
            let lattice_session::store::BackupCleanupFailure { path, reason } = warning;
            lattice_ipc::StoreBackupCleanupWarning { path, reason }
        })
        .collect();
    lattice_ipc::StoreUpgradeReport {
        from_version,
        to_version,
        backup_path,
        removed_old_backups,
        cleanup_warnings,
    }
}

pub(crate) fn safe_upgrade_error(
    error: crate::session::ApiError,
    fallback: &str,
) -> (String, Option<Box<lattice_ipc::StoreDiagnostic>>) {
    let local = lattice_ipc::LocalError::from(error);
    let reason = match local.store.as_deref() {
        Some(lattice_ipc::StoreDiagnostic::Corruption { table, key }) => {
            format!("会话库校验发现损坏（表 {table}，键 {key}）")
        }
        Some(lattice_ipc::StoreDiagnostic::UnsupportedVersion {
            table,
            key,
            found,
            supported,
            ..
        }) => format!("会话库格式不符（表 {table}，键 {key}，版本 {found}，支持 {supported}）"),
        Some(lattice_ipc::StoreDiagnostic::NotInitialized { .. }) => "会话库尚未初始化".into(),
        Some(lattice_ipc::StoreDiagnostic::LegacyStores { .. }) => "发现旧式会话库".into(),
        None => fallback.into(),
    };
    (reason, local.store)
}

pub(crate) fn before_commit(
    from_version: u32,
    to_version: u32,
    failed_version: u32,
    stage: lattice_session::store::UpgradeFailureStage,
    backup_path: Option<std::path::PathBuf>,
    detail: String,
    source: Option<Box<lattice_session::store::StoreError>>,
) -> lattice_ipc::StoreUpgradeResult {
    let stage = match stage {
        lattice_session::store::UpgradeFailureStage::Backup => {
            lattice_ipc::StoreUpgradeFailureStage::Backup
        }
        lattice_session::store::UpgradeFailureStage::PrepareTransaction => {
            lattice_ipc::StoreUpgradeFailureStage::PrepareTransaction
        }
        lattice_session::store::UpgradeFailureStage::Transform => {
            lattice_ipc::StoreUpgradeFailureStage::Transform
        }
        lattice_session::store::UpgradeFailureStage::Validate => {
            lattice_ipc::StoreUpgradeFailureStage::Validate
        }
    };
    let (reason, store) = match source {
        Some(error) => {
            let fallback = match stage {
                lattice_ipc::StoreUpgradeFailureStage::Backup => "写出升级副本失败",
                lattice_ipc::StoreUpgradeFailureStage::PrepareTransaction => "准备升级事务失败",
                lattice_ipc::StoreUpgradeFailureStage::Transform => "转换会话库记录失败",
                lattice_ipc::StoreUpgradeFailureStage::Validate => "校验升级后的会话库失败",
            };
            safe_upgrade_error((*error).into(), fallback)
        }
        None => (detail, None),
    };
    lattice_ipc::StoreUpgradeResult::BeforeCommitFailed {
        from_version,
        to_version,
        failed_version,
        stage,
        backup_path,
        reason,
        store,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use lattice_conversation::{Effort, InputModality, ModelId, ModelRef, ProviderId};

    use super::*;

    #[test]
    fn enum_conversions_cover_every_branch() {
        for (label, ipc_q, expected_llm_q) in [
            (
                "query/list_some",
                lattice_ipc::ModelCandidateQuery::List {
                    provider: Some(ProviderId::parse("openai").unwrap()),
                    ready_only: true,
                },
                lattice_llm::ModelCandidateQuery::List {
                    provider: Some(ProviderId::parse("openai").unwrap()),
                    ready_only: true,
                },
            ),
            (
                "query/list_none",
                lattice_ipc::ModelCandidateQuery::List {
                    provider: None,
                    ready_only: false,
                },
                lattice_llm::ModelCandidateQuery::List {
                    provider: None,
                    ready_only: false,
                },
            ),
            (
                "query/target",
                lattice_ipc::ModelCandidateQuery::Target(ModelRef::parse("openai/gpt-5").unwrap()),
                lattice_llm::ModelCandidateQuery::Target(ModelRef::parse("openai/gpt-5").unwrap()),
            ),
        ] {
            assert_eq!(
                model_query(&ipc_q),
                expected_llm_q,
                "{label} IPC 到 llm 查询转换结果不符"
            );
        }

        for (label, llm_req, expected_ipc_req) in [
            (
                "requirement/declaration",
                lattice_llm::ConfigurationRequirement::Declaration,
                lattice_ipc::ConfigurationRequirement::Declaration,
            ),
            (
                "requirement/api_key",
                lattice_llm::ConfigurationRequirement::ApiKey,
                lattice_ipc::ConfigurationRequirement::ApiKey,
            ),
            (
                "requirement/chatgpt_login",
                lattice_llm::ConfigurationRequirement::ChatgptLogin,
                lattice_ipc::ConfigurationRequirement::ChatgptLogin,
            ),
            (
                "requirement/vertex_client",
                lattice_llm::ConfigurationRequirement::VertexClient,
                lattice_ipc::ConfigurationRequirement::VertexClient,
            ),
            (
                "requirement/vertex_login",
                lattice_llm::ConfigurationRequirement::VertexLogin,
                lattice_ipc::ConfigurationRequirement::VertexLogin,
            ),
        ] {
            assert_eq!(
                configuration_requirement(llm_req),
                expected_ipc_req,
                "{label} llm 到 IPC 配置要求转换结果不符"
            );
        }

        for (label, llm_avail, expected_ipc_avail) in [
            (
                "availability/ready",
                lattice_llm::Availability::Ready,
                lattice_ipc::Availability::Ready,
            ),
            (
                "availability/unconfigured_declaration",
                lattice_llm::Availability::Unconfigured {
                    requirement: lattice_llm::ConfigurationRequirement::Declaration,
                },
                lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::Declaration,
                },
            ),
            (
                "availability/unconfigured_api_key",
                lattice_llm::Availability::Unconfigured {
                    requirement: lattice_llm::ConfigurationRequirement::ApiKey,
                },
                lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::ApiKey,
                },
            ),
            (
                "availability/unconfigured_chatgpt_login",
                lattice_llm::Availability::Unconfigured {
                    requirement: lattice_llm::ConfigurationRequirement::ChatgptLogin,
                },
                lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::ChatgptLogin,
                },
            ),
            (
                "availability/unconfigured_vertex_client",
                lattice_llm::Availability::Unconfigured {
                    requirement: lattice_llm::ConfigurationRequirement::VertexClient,
                },
                lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::VertexClient,
                },
            ),
            (
                "availability/unconfigured_vertex_login",
                lattice_llm::Availability::Unconfigured {
                    requirement: lattice_llm::ConfigurationRequirement::VertexLogin,
                },
                lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::VertexLogin,
                },
            ),
            (
                "availability/invalid",
                lattice_llm::Availability::Invalid {
                    reason: "invalid base_url in providers.toml".to_owned(),
                },
                lattice_ipc::Availability::Invalid {
                    reason: "invalid base_url in providers.toml".to_owned(),
                },
            ),
        ] {
            assert_eq!(
                availability(llm_avail),
                expected_ipc_avail,
                "{label} llm 到 IPC 可用性转换结果不符"
            );
        }

        for (label, llm_rev, expected_ipc_rev) in [
            (
                "revocation/confirmed",
                lattice_llm::auth::RevocationStatus::Confirmed,
                lattice_ipc::RevocationStatus::Confirmed,
            ),
            (
                "revocation/unconfirmed",
                lattice_llm::auth::RevocationStatus::Unconfirmed,
                lattice_ipc::RevocationStatus::Unconfirmed,
            ),
            (
                "revocation/not_needed",
                lattice_llm::auth::RevocationStatus::NotNeeded,
                lattice_ipc::RevocationStatus::NotNeeded,
            ),
        ] {
            assert_eq!(
                revocation_status(llm_rev),
                expected_ipc_rev,
                "{label} 吊销状态转换结果不符"
            );
        }
    }

    #[test]
    fn struct_conversions_cover_full_and_minimal() {
        let price_full = lattice_llm::ModelPrice {
            input: Some(1.25),
            output: Some(10.0),
            cache_read: Some(0.125),
            cache_write: Some(1.5625),
        };
        let price_minimal = lattice_llm::ModelPrice {
            input: None,
            output: None,
            cache_read: None,
            cache_write: None,
        };
        assert_eq!(
            model_price(price_full.clone()),
            lattice_ipc::ModelPrice {
                input: Some(1.25),
                output: Some(10.0),
                cache_read: Some(0.125),
                cache_write: Some(1.5625),
            },
            "model_price/full 转换结果不符"
        );
        assert_eq!(
            model_price(price_minimal),
            lattice_ipc::ModelPrice {
                input: None,
                output: None,
                cache_read: None,
                cache_write: None,
            },
            "model_price/minimal 转换结果不符"
        );

        let candidate_full = lattice_llm::ModelCandidate {
            provider: ProviderId::parse("openai").unwrap(),
            model: ModelId::parse("gpt-5").unwrap(),
            name: Some("GPT-5".to_owned()),
            context: Some(400_000),
            output: Some(128_000),
            input: Some(vec![
                InputModality::Text,
                InputModality::Image,
                InputModality::Audio,
                InputModality::Video,
            ]),
            supported_efforts: vec![Effort::Low, Effort::Medium, Effort::High],
            cost: Some(price_full),
            availability: lattice_llm::Availability::Ready,
        };
        let candidate_minimal = lattice_llm::ModelCandidate {
            provider: ProviderId::parse("local").unwrap(),
            model: ModelId::parse("plain-v1").unwrap(),
            name: None,
            context: None,
            output: None,
            input: None,
            supported_efforts: Vec::new(),
            cost: None,
            availability: lattice_llm::Availability::Unconfigured {
                requirement: lattice_llm::ConfigurationRequirement::ApiKey,
            },
        };
        assert_eq!(
            model_candidate(candidate_full.clone()),
            lattice_ipc::ModelCandidate {
                provider: ProviderId::parse("openai").unwrap(),
                model: ModelId::parse("gpt-5").unwrap(),
                name: Some("GPT-5".to_owned()),
                context: Some(400_000),
                output: Some(128_000),
                input: Some(vec![
                    InputModality::Text,
                    InputModality::Image,
                    InputModality::Audio,
                    InputModality::Video,
                ]),
                supported_efforts: vec![Effort::Low, Effort::Medium, Effort::High],
                cost: Some(lattice_ipc::ModelPrice {
                    input: Some(1.25),
                    output: Some(10.0),
                    cache_read: Some(0.125),
                    cache_write: Some(1.5625),
                }),
                availability: lattice_ipc::Availability::Ready,
            },
            "model_candidate/full 转换结果不符"
        );
        assert_eq!(
            model_candidate(candidate_minimal.clone()),
            lattice_ipc::ModelCandidate {
                provider: ProviderId::parse("local").unwrap(),
                model: ModelId::parse("plain-v1").unwrap(),
                name: None,
                context: None,
                output: None,
                input: None,
                supported_efforts: Vec::new(),
                cost: None,
                availability: lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::ApiKey,
                },
            },
            "model_candidate/minimal 转换结果不符"
        );

        let warning_full = lattice_llm::ModelWarning {
            provider: Some("openai".to_owned()),
            message: "cached catalog is older than 7 days".to_owned(),
        };
        let warning_minimal = lattice_llm::ModelWarning {
            provider: None,
            message: "using built-in model metadata".to_owned(),
        };
        assert_eq!(
            model_warning(warning_full.clone()),
            lattice_ipc::ModelWarning {
                provider: Some("openai".to_owned()),
                message: "cached catalog is older than 7 days".to_owned(),
            },
            "model_warning/full 转换结果不符"
        );
        assert_eq!(
            model_warning(warning_minimal.clone()),
            lattice_ipc::ModelWarning {
                provider: None,
                message: "using built-in model metadata".to_owned(),
            },
            "model_warning/minimal 转换结果不符"
        );

        let candidates_full = lattice_llm::ModelCandidates {
            models: vec![candidate_full, candidate_minimal],
            warnings: vec![warning_full, warning_minimal],
        };
        let candidates_minimal = lattice_llm::ModelCandidates {
            models: Vec::new(),
            warnings: Vec::new(),
        };
        assert_eq!(
            model_candidates(candidates_full),
            lattice_ipc::ModelCandidates {
                models: vec![
                    lattice_ipc::ModelCandidate {
                        provider: ProviderId::parse("openai").unwrap(),
                        model: ModelId::parse("gpt-5").unwrap(),
                        name: Some("GPT-5".to_owned()),
                        context: Some(400_000),
                        output: Some(128_000),
                        input: Some(vec![
                            InputModality::Text,
                            InputModality::Image,
                            InputModality::Audio,
                            InputModality::Video,
                        ]),
                        supported_efforts: vec![Effort::Low, Effort::Medium, Effort::High],
                        cost: Some(lattice_ipc::ModelPrice {
                            input: Some(1.25),
                            output: Some(10.0),
                            cache_read: Some(0.125),
                            cache_write: Some(1.5625),
                        }),
                        availability: lattice_ipc::Availability::Ready,
                    },
                    lattice_ipc::ModelCandidate {
                        provider: ProviderId::parse("local").unwrap(),
                        model: ModelId::parse("plain-v1").unwrap(),
                        name: None,
                        context: None,
                        output: None,
                        input: None,
                        supported_efforts: Vec::new(),
                        cost: None,
                        availability: lattice_ipc::Availability::Unconfigured {
                            requirement: lattice_ipc::ConfigurationRequirement::ApiKey,
                        },
                    },
                ],
                warnings: vec![
                    lattice_ipc::ModelWarning {
                        provider: Some("openai".to_owned()),
                        message: "cached catalog is older than 7 days".to_owned(),
                    },
                    lattice_ipc::ModelWarning {
                        provider: None,
                        message: "using built-in model metadata".to_owned(),
                    },
                ],
            },
            "model_candidates/full 转换结果不符"
        );
        assert_eq!(
            model_candidates(candidates_minimal),
            lattice_ipc::ModelCandidates {
                models: Vec::new(),
                warnings: Vec::new(),
            },
            "model_candidates/minimal 转换结果不符"
        );

        let providers_path = Path::new("/home/dev/.lattice/providers.toml");
        let provider_status_ready = lattice_llm::auth::ProviderAuthStatus {
            provider: "chatgpt".to_owned(),
            availability: lattice_llm::Availability::Ready,
            email: Some("dev@example.com".to_owned()),
            expires_at: Some("2026-06-01T00:00:00Z".to_owned()),
        };
        let provider_status_unconfigured = lattice_llm::auth::ProviderAuthStatus {
            provider: "openai".to_owned(),
            availability: lattice_llm::Availability::Unconfigured {
                requirement: lattice_llm::ConfigurationRequirement::ApiKey,
            },
            email: None,
            expires_at: None,
        };
        let provider_status_declaration = lattice_llm::auth::ProviderAuthStatus {
            provider: "lmstudio".to_owned(),
            availability: lattice_llm::Availability::Unconfigured {
                requirement: lattice_llm::ConfigurationRequirement::Declaration,
            },
            email: None,
            expires_at: None,
        };
        assert_eq!(
            provider_auth_status(providers_path, provider_status_ready.clone()),
            lattice_ipc::ProviderAuthStatus {
                provider: "chatgpt".to_owned(),
                availability: lattice_ipc::Availability::Ready,
                email: Some("dev@example.com".to_owned()),
                expires_at: Some("2026-06-01T00:00:00Z".to_owned()),
                diagnostic: None,
            },
            "provider_auth_status/ready 转换结果不符"
        );
        assert_eq!(
            provider_auth_status(providers_path, provider_status_unconfigured.clone()),
            lattice_ipc::ProviderAuthStatus {
                provider: "openai".to_owned(),
                availability: lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::ApiKey,
                },
                email: None,
                expires_at: None,
                diagnostic: Some(
                    "provider \"openai\" has no API key configured; run lattice auth set openai"
                        .to_owned()
                ),
            },
            "provider_auth_status/unconfigured_api_key 转换结果不符"
        );
        assert_eq!(
            provider_auth_status(providers_path, provider_status_declaration.clone()),
            lattice_ipc::ProviderAuthStatus {
                provider: "lmstudio".to_owned(),
                availability: lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::Declaration,
                },
                email: None,
                expires_at: None,
                diagnostic: Some(
                    "provider \"lmstudio\" is not declared; add [providers.lmstudio] in /home/dev/.lattice/providers.toml"
                        .to_owned()
                ),
            },
            "provider_auth_status/unconfigured_declaration 转换结果不符"
        );
        assert_eq!(
            provider_auth_status(
                providers_path,
                lattice_llm::auth::ProviderAuthStatus {
                    provider: "vertex".to_owned(),
                    availability: lattice_llm::Availability::Unconfigured {
                        requirement: lattice_llm::ConfigurationRequirement::VertexClient,
                    },
                    email: None,
                    expires_at: None,
                },
            ),
            lattice_ipc::ProviderAuthStatus {
                provider: "vertex".to_owned(),
                availability: lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::VertexClient,
                },
                email: None,
                expires_at: None,
                diagnostic: Some(
                    "Vertex OAuth client is not configured; run lattice auth set vertex".to_owned()
                ),
            },
            "provider_auth_status/unconfigured_vertex_client 转换结果不符"
        );
        assert_eq!(
            provider_auth_status(
                providers_path,
                lattice_llm::auth::ProviderAuthStatus {
                    provider: "vertex".to_owned(),
                    availability: lattice_llm::Availability::Unconfigured {
                        requirement: lattice_llm::ConfigurationRequirement::VertexLogin,
                    },
                    email: None,
                    expires_at: None,
                },
            ),
            lattice_ipc::ProviderAuthStatus {
                provider: "vertex".to_owned(),
                availability: lattice_ipc::Availability::Unconfigured {
                    requirement: lattice_ipc::ConfigurationRequirement::VertexLogin,
                },
                email: None,
                expires_at: None,
                diagnostic: Some(
                    "Vertex is not signed in; run lattice auth login vertex".to_owned()
                ),
            },
            "provider_auth_status/unconfigured_vertex_login 转换结果不符"
        );

        let auth_status_full = lattice_llm::auth::AuthStatus {
            providers_path: providers_path.to_path_buf(),
            providers: vec![
                provider_status_ready,
                provider_status_unconfigured,
                provider_status_declaration,
            ],
            error: Some("auth.json: permissions are too open".to_owned()),
        };
        let auth_status_minimal = lattice_llm::auth::AuthStatus {
            providers_path: providers_path.to_path_buf(),
            providers: Vec::new(),
            error: None,
        };
        assert_eq!(
            auth_status(auth_status_full),
            lattice_ipc::AuthStatus {
                providers_path: providers_path.to_path_buf(),
                providers: vec![
                    lattice_ipc::ProviderAuthStatus {
                        provider: "chatgpt".to_owned(),
                        availability: lattice_ipc::Availability::Ready,
                        email: Some("dev@example.com".to_owned()),
                        expires_at: Some("2026-06-01T00:00:00Z".to_owned()),
                        diagnostic: None,
                    },
                    lattice_ipc::ProviderAuthStatus {
                        provider: "openai".to_owned(),
                        availability: lattice_ipc::Availability::Unconfigured {
                            requirement: lattice_ipc::ConfigurationRequirement::ApiKey,
                        },
                        email: None,
                        expires_at: None,
                        diagnostic: Some(
                            "provider \"openai\" has no API key configured; run lattice auth set openai"
                                .to_owned()
                        ),
                    },
                    lattice_ipc::ProviderAuthStatus {
                        provider: "lmstudio".to_owned(),
                        availability: lattice_ipc::Availability::Unconfigured {
                            requirement: lattice_ipc::ConfigurationRequirement::Declaration,
                        },
                        email: None,
                        expires_at: None,
                        diagnostic: Some(
                            "provider \"lmstudio\" is not declared; add [providers.lmstudio] in /home/dev/.lattice/providers.toml"
                                .to_owned()
                        ),
                    },
                ],
                error: Some("auth.json: permissions are too open".to_owned()),
            },
            "auth_status/full 转换结果不符"
        );
        assert_eq!(
            auth_status(auth_status_minimal),
            lattice_ipc::AuthStatus {
                providers_path: providers_path.to_path_buf(),
                providers: Vec::new(),
                error: None,
            },
            "auth_status/minimal 转换结果不符"
        );
    }

    #[test]
    fn store_format_conversion_and_upgrade_failure_redaction() {
        use lattice_ipc as w;
        use lattice_session::store as s;
        assert_eq!(
            store_format(s::StoreFormatStatus::NotInitialized),
            w::StoreFormatStatus::NotInitialized
        );
        assert_eq!(
            store_format(s::StoreFormatStatus::Current { version: 11 }),
            w::StoreFormatStatus::Current { version: 11 }
        );
        let mapped = before_commit(
            10,
            11,
            11,
            s::UpgradeFailureStage::Validate,
            Some("/tmp/backup".into()),
            "secret-body".into(),
            Some(Box::new(s::StoreError::Corruption {
                table: "nodes".into(),
                key: "1".into(),
                detail: "secret-body".into(),
            })),
        );
        assert_eq!(
            mapped,
            w::StoreUpgradeResult::BeforeCommitFailed {
                from_version: 10,
                to_version: 11,
                failed_version: 11,
                stage: w::StoreUpgradeFailureStage::Validate,
                backup_path: Some("/tmp/backup".into()),
                reason: "会话库校验发现损坏（表 nodes，键 1）".into(),
                store: Some(Box::new(w::StoreDiagnostic::Corruption {
                    table: "nodes".into(),
                    key: "1".into()
                }))
            }
        );
        assert!(
            !serde_json::to_string(&mapped)
                .unwrap()
                .contains("secret-body")
        );
    }

    #[test]
    fn store_upgrade_full_minimal_fields_and_safe_stage_reasons() {
        use lattice_ipc as w;
        use lattice_session::store as s;
        for full in [false, true] {
            let backups = if full {
                vec!["/tmp/旧副本".into(), "/tmp/另一副本".into()]
            } else {
                vec![]
            };
            assert_eq!(
                store_format(s::StoreFormatStatus::UpgradeAvailable(s::UpgradePlan {
                    from_version: 11,
                    to_version: 12,
                    backup_path: "/tmp/本次副本".into(),
                    old_backups: backups.clone()
                })),
                w::StoreFormatStatus::UpgradeAvailable {
                    plan: w::StoreUpgradePlan {
                        from_version: 11,
                        to_version: 12,
                        backup_path: "/tmp/本次副本".into(),
                        old_backups: backups.clone()
                    }
                }
            );
            assert_eq!(
                store_format(s::StoreFormatStatus::BackupExists(s::UpgradePlan {
                    from_version: 11,
                    to_version: 12,
                    backup_path: "/tmp/本次副本".into(),
                    old_backups: backups.clone()
                })),
                w::StoreFormatStatus::BackupExists {
                    plan: w::StoreUpgradePlan {
                        from_version: 11,
                        to_version: 12,
                        backup_path: "/tmp/本次副本".into(),
                        old_backups: backups.clone()
                    }
                }
            );
            assert_eq!(
                upgrade_report(s::UpgradeReport {
                    from_version: 11,
                    to_version: 12,
                    backup_path: "/tmp/本次副本".into(),
                    removed_old_backups: backups.clone(),
                    cleanup_warnings: if full {
                        vec![s::BackupCleanupFailure {
                            path: "/tmp/残留副本".into(),
                            reason: "无法删除".into(),
                        }]
                    } else {
                        vec![]
                    }
                }),
                w::StoreUpgradeReport {
                    from_version: 11,
                    to_version: 12,
                    backup_path: "/tmp/本次副本".into(),
                    removed_old_backups: backups,
                    cleanup_warnings: if full {
                        vec![w::StoreBackupCleanupWarning {
                            path: "/tmp/残留副本".into(),
                            reason: "无法删除".into(),
                        }]
                    } else {
                        vec![]
                    }
                }
            );
        }
        assert_eq!(
            store_format(s::StoreFormatStatus::HardCut(s::HardCutInfo {
                from_version: 11,
                to_version: 13,
                cut_version: 12,
                reason: "无法转换"
            })),
            w::StoreFormatStatus::HardCut {
                info: w::StoreHardCutInfo {
                    from_version: 11,
                    to_version: 13,
                    cut_version: 12,
                    reason: "无法转换".into()
                }
            }
        );
        for (source, expected) in [
            (
                s::NoMigrationReason::BelowRetentionFloor { min_version: 11 },
                w::StoreNoMigrationReason::BelowRetentionFloor { min_version: 11 },
            ),
            (
                s::NoMigrationReason::NewerThanSupported,
                w::StoreNoMigrationReason::NewerThanSupported,
            ),
        ] {
            assert_eq!(
                store_format(s::StoreFormatStatus::NoMigrationPath(
                    s::NoMigrationPathInfo {
                        found_version: 10,
                        supported_version: 11,
                        reason: source
                    }
                )),
                w::StoreFormatStatus::NoMigrationPath {
                    info: w::StoreNoMigrationPathInfo {
                        found_version: 10,
                        supported_version: 11,
                        reason: expected
                    }
                }
            );
        }
        for (stage, expected_stage, message) in [
            (
                s::UpgradeFailureStage::Backup,
                w::StoreUpgradeFailureStage::Backup,
                "写出升级副本失败",
            ),
            (
                s::UpgradeFailureStage::PrepareTransaction,
                w::StoreUpgradeFailureStage::PrepareTransaction,
                "准备升级事务失败",
            ),
            (
                s::UpgradeFailureStage::Transform,
                w::StoreUpgradeFailureStage::Transform,
                "转换会话库记录失败",
            ),
            (
                s::UpgradeFailureStage::Validate,
                w::StoreUpgradeFailureStage::Validate,
                "校验升级后的会话库失败",
            ),
        ] {
            let value = before_commit(
                11,
                13,
                12,
                stage,
                None,
                "secret-body".into(),
                Some(Box::new(s::StoreError::WriteDisabled)),
            );
            assert_eq!(
                value,
                w::StoreUpgradeResult::BeforeCommitFailed {
                    from_version: 11,
                    to_version: 13,
                    failed_version: 12,
                    stage: expected_stage,
                    backup_path: None,
                    reason: message.into(),
                    store: None
                }
            );
            let value = before_commit(11, 13, 12, stage, None, "转换器提供的说明".into(), None);
            assert_eq!(
                value,
                w::StoreUpgradeResult::BeforeCommitFailed {
                    from_version: 11,
                    to_version: 13,
                    failed_version: 12,
                    stage: expected_stage,
                    backup_path: None,
                    reason: "转换器提供的说明".into(),
                    store: None
                }
            );
        }
    }

    #[tokio::test]
    async fn store_upgrade_results_match_all_eight_wire_outcomes() {
        use crate::stores::{StoreManager, StoreUpgradeOps, UpgradeResult};
        use lattice_ipc as w;
        use lattice_session::store as s;
        use std::sync::{Arc, Mutex};
        struct Reply(Mutex<Option<UpgradeResult>>);
        impl StoreUpgradeOps for Reply {
            fn upgrade(&self, _: &lattice_session::StateLayout) -> UpgradeResult {
                self.0.lock().unwrap().take().unwrap()
            }
        }
        let hard_cut = s::HardCutInfo {
            from_version: 11,
            to_version: 13,
            cut_version: 12,
            reason: "无法转换",
        };
        let no_path = s::NoMigrationPathInfo {
            found_version: 10,
            supported_version: 11,
            reason: s::NoMigrationReason::BelowRetentionFloor { min_version: 11 },
        };
        let results = [
            (
                UpgradeResult::AlreadyCurrent { version: 11 },
                w::StoreUpgradeResult::AlreadyCurrent { version: 11 },
            ),
            (
                UpgradeResult::Upgraded(s::UpgradeReport {
                    from_version: 11,
                    to_version: 12,
                    backup_path: "/tmp/副本".into(),
                    removed_old_backups: vec!["/tmp/旧副本".into()],
                    cleanup_warnings: vec![s::BackupCleanupFailure {
                        path: "/tmp/残留副本".into(),
                        reason: "无法删除".into(),
                    }],
                }),
                w::StoreUpgradeResult::Upgraded {
                    report: w::StoreUpgradeReport {
                        from_version: 11,
                        to_version: 12,
                        backup_path: "/tmp/副本".into(),
                        removed_old_backups: vec!["/tmp/旧副本".into()],
                        cleanup_warnings: vec![w::StoreBackupCleanupWarning {
                            path: "/tmp/残留副本".into(),
                            reason: "无法删除".into(),
                        }],
                    },
                },
            ),
            (
                UpgradeResult::HardCut(hard_cut),
                w::StoreUpgradeResult::HardCut {
                    info: w::StoreHardCutInfo {
                        from_version: 11,
                        to_version: 13,
                        cut_version: 12,
                        reason: "无法转换".into(),
                    },
                },
            ),
            (
                UpgradeResult::NoMigrationPath(no_path),
                w::StoreUpgradeResult::NoMigrationPath {
                    info: w::StoreNoMigrationPathInfo {
                        found_version: 10,
                        supported_version: 11,
                        reason: w::StoreNoMigrationReason::BelowRetentionFloor { min_version: 11 },
                    },
                },
            ),
            (
                UpgradeResult::BeforeCommit {
                    from_version: 11,
                    to_version: 12,
                    failed_version: 12,
                    stage: s::UpgradeFailureStage::Transform,
                    backup_path: None,
                    detail: "转换失败".into(),
                    source: None,
                },
                w::StoreUpgradeResult::BeforeCommitFailed {
                    from_version: 11,
                    to_version: 12,
                    failed_version: 12,
                    stage: w::StoreUpgradeFailureStage::Transform,
                    backup_path: None,
                    reason: "转换失败".into(),
                    store: None,
                },
            ),
        ];
        for (source, expected) in results {
            let dir = tempfile::tempdir().unwrap();
            let layout = lattice_session::StateLayout::in_state_root(dir.path());
            drop(s::SessionStore::create(&layout).unwrap());
            let manager = StoreManager::new(layout);
            *manager.upgrade_ops.lock().unwrap() = Some(Arc::new(Reply(Mutex::new(Some(source)))));
            assert_eq!(manager.upgrade_store(()).await.unwrap(), expected);
        }
        // 核对提交后的三种结果仍经真实重开产生，比较完整线上字段。
        let current = crate::current_store_format_version();
        for version in [Some(current), Some(10), None] {
            let dir = tempfile::tempdir().unwrap();
            let layout = lattice_session::StateLayout::in_state_root(dir.path());
            if let Some(version) = version {
                drop(s::SessionStore::create(&layout).unwrap());
                if version == 10 {
                    s::rewrite_test_store_meta_version(&layout, version).unwrap();
                }
            }
            let path = layout.lattice_root().join("lattice.redb");
            let backup = layout.lattice_root().join("lattice.redb.v10.bak");
            let expected = match version {
                Some(v) if v == current => w::StoreUpgradeResult::CommitVerifiedUpgraded {
                    from_version: 10,
                    to_version: current,
                    backup_path: backup.clone(),
                },
                Some(10) => w::StoreUpgradeResult::CommitVerifiedNotUpgraded {
                    from_version: 10,
                    to_version: current,
                    backup_path: backup.clone(),
                },
                None => w::StoreUpgradeResult::CommitOutcomeUnknown {
                    from_version: 10,
                    to_version: current,
                    backup_path: backup.clone(),
                    reason: "会话库尚未初始化".into(),
                    store: Some(Box::new(w::StoreDiagnostic::NotInitialized { path })),
                },
                _ => unreachable!("仅使用两种格式夹具"),
            };
            let manager = StoreManager::new(layout);
            *manager.upgrade_ops.lock().unwrap() = Some(Arc::new(Reply(Mutex::new(Some(
                UpgradeResult::CommitUncertain {
                    from_version: 10,
                    to_version: current,
                    backup_path: backup,
                },
            )))));
            assert_eq!(manager.upgrade_store(()).await.unwrap(), expected);
        }
    }
}
