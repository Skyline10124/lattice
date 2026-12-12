// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;
use lattice_conversation::ProviderId;
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Document {
    version: u64,
    #[serde(deserialize_with = "providers")]
    pub(super) providers: BTreeMap<String, Credential>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            version: 1,
            providers: BTreeMap::new(),
        }
    }
}

impl Document {
    pub(super) fn values(&self) -> Vec<&str> {
        let mut values = Vec::new();
        for credential in self.providers.values() {
            match credential {
                Credential::ApiKey { key } => values.push(key.0.as_str()),
                Credential::Chatgpt {
                    host_id,
                    client_id,
                    account,
                    tokens,
                } => {
                    values.push(host_id.0.as_str());
                    if let Some(client_id) = client_id {
                        values.push(client_id.0.as_str());
                    }
                    if let Some(account) = account {
                        values.push(account.subject.0.as_str());
                    }
                    if let Some(tokens) = tokens {
                        values.extend([
                            tokens.access_token.0.as_str(),
                            tokens.refresh_token.0.as_str(),
                            tokens.id_token.0.as_str(),
                        ]);
                    }
                }
                Credential::Vertex {
                    client_id,
                    client_secret,
                    account,
                    tokens,
                    ..
                } => {
                    values.push(client_id.0.as_str());
                    values.push(client_secret.0.as_str());
                    if let Some(account) = account {
                        values.push(account.subject.0.as_str());
                    }
                    if let Some(tokens) = tokens {
                        values.extend([
                            tokens.access_token.0.as_str(),
                            tokens.refresh_token.0.as_str(),
                            tokens.id_token.0.as_str(),
                        ]);
                    }
                }
            }
        }
        // 先替换长值，避免较短凭据遮住长凭据的一部分后留下后缀。
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        values
    }

    pub(super) fn redactor(
        &self,
        shape_policy: lattice_redact::ShapePolicy,
    ) -> lattice_redact::Redactor {
        lattice_redact::Redactor::new(
            self.values(),
            lattice_redact::KnownSecretPolicy::AnyNonEmpty,
            shape_policy,
        )
    }

    pub(super) fn redact(&self, message: &str) -> String {
        self.redactor(lattice_redact::ShapePolicy::Full)
            .redact(message)
    }

    pub(super) fn redact_identifier(&self, identifier: &str) -> String {
        self.redactor(lattice_redact::ShapePolicy::ExplicitOnly)
            .redact(identifier)
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Credential {
    ApiKey {
        key: Secret,
    },
    Chatgpt {
        host_id: Secret,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        client_id: Option<Secret>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            default,
            deserialize_with = "optional_object"
        )]
        account: Option<Account>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            default,
            deserialize_with = "optional_object"
        )]
        tokens: Option<Tokens>,
    },
    Vertex {
        client_id: Secret,
        client_secret: Secret,
        project: String,
        location: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        quota_project: Option<String>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            default,
            deserialize_with = "optional_object"
        )]
        account: Option<Account>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            default,
            deserialize_with = "optional_object"
        )]
        tokens: Option<Tokens>,
    },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Account {
    pub(super) subject: Secret,
    pub(super) email: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Tokens {
    pub(super) access_token: Secret,
    pub(super) refresh_token: Secret,
    pub(super) id_token: Secret,
    #[serde(deserialize_with = "timestamp")]
    pub(super) expires_at: String,
    pub(super) scopes: Vec<String>,
}

fn timestamp<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let value = String::deserialize(d)?;
    chrono::DateTime::parse_from_rfc3339(&value)
        .map_err(|_| serde::de::Error::custom("invalid expiry"))?;
    Ok(value)
}

fn optional_object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    object(d).map(Some)
}

fn object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object(std::marker::PhantomData))
}

fn providers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Credential>, D::Error> {
    struct Providers;
    impl<'de> Visitor<'de> for Providers {
        type Value = BTreeMap<String, Credential>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique provider entries")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut entries = BTreeMap::new();
            struct Entry(Credential);
            impl<'de> Deserialize<'de> for Entry {
                fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                    object(d).map(Self)
                }
            }
            while let Some((id, Entry(credential))) = map.next_entry::<String, Entry>()? {
                if entries.insert(id, credential).is_some() {
                    return Err(serde::de::Error::custom("duplicate provider"));
                }
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Providers)
}

pub(super) fn parse(bytes: &[u8]) -> Result<Document, AuthError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let document: Document = object(&mut deserializer)
        .map_err(|_| AuthError::InvalidFile("invalid credential structure"))?;
    deserializer
        .end()
        .map_err(|_| AuthError::InvalidFile("invalid credential structure"))?;
    if document.version != 1 {
        return Err(AuthError::InvalidFile("unsupported version (expected 1)"));
    }
    for (id, credential) in &document.providers {
        ProviderId::parse(id).map_err(|_| AuthError::InvalidFile("invalid provider id"))?;
        match credential {
            Credential::ApiKey { key } => {
                if id == "chatgpt" {
                    return Err(AuthError::InvalidFile("chatgpt requires a chatgpt entry"));
                }
                if id == "vertex" {
                    return Err(AuthError::InvalidFile("vertex requires a vertex entry"));
                }
                validate_key(&key.0).map_err(|_| AuthError::InvalidFile("invalid API key"))?;
            }
            Credential::Chatgpt {
                host_id,
                client_id,
                account,
                tokens,
            } => {
                if id != "chatgpt"
                    || host_id.0.is_empty()
                    || client_id.as_ref().is_some_and(|value| value.0.is_empty())
                    || account
                        .as_ref()
                        .is_some_and(|value| value.subject.0.is_empty() || value.email.is_empty())
                    || tokens.is_some() && (client_id.is_none() || account.is_none())
                {
                    return Err(AuthError::InvalidFile("invalid chatgpt entry"));
                }
                if tokens.as_ref().is_some_and(|tokens| {
                    [
                        &tokens.access_token,
                        &tokens.refresh_token,
                        &tokens.id_token,
                    ]
                    .iter()
                    .any(|value| value.0.is_empty())
                }) {
                    return Err(AuthError::InvalidFile("invalid chatgpt tokens"));
                }
            }
            Credential::Vertex {
                client_id,
                client_secret,
                project,
                location,
                quota_project,
                account,
                tokens,
            } => {
                if id != "vertex"
                    || validate_key(&client_id.0).is_err()
                    || validate_key(&client_secret.0).is_err()
                    || crate::provider::validate_gcp_project_id(project).is_err()
                    || crate::provider::validate_vertex_location(location).is_err()
                    || quota_project
                        .as_deref()
                        .is_some_and(|qp| crate::provider::validate_gcp_project_id(qp).is_err())
                    || account.is_some() != tokens.is_some()
                    || account
                        .as_ref()
                        .is_some_and(|value| value.subject.0.is_empty() || value.email.is_empty())
                {
                    return Err(AuthError::InvalidFile("invalid vertex entry"));
                }
                if tokens.as_ref().is_some_and(|tokens| {
                    [
                        &tokens.access_token,
                        &tokens.refresh_token,
                        &tokens.id_token,
                    ]
                    .iter()
                    .any(|value| value.0.is_empty())
                }) {
                    return Err(AuthError::InvalidFile("invalid vertex tokens"));
                }
            }
        }
    }
    Ok(document)
}
