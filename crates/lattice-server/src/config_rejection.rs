// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use std::fmt;

use lattice_redact::{KnownSecretPolicy, Redactor, ShapePolicy};

const MAX_REASON_CHARS: usize = 1024;
const MIN_KNOWN_SECRET_CHARS: usize = 8;

/// 已脱敏并规范化的配置诊断，不提供绕过处理的字符串转换或反序列化入口。
#[derive(Clone, Debug)]
pub struct ConfigRejection(String);

impl ConfigRejection {
    pub(crate) fn new(message: &str, auth: Option<&lattice_llm::auth::AuthStore>) -> Self {
        let reason = auth
            .and_then(|auth| {
                auth.with_credential_values(|known| redact_config_message(message, known))
                    .ok()
            })
            .unwrap_or_else(|| redact_config_message(message, &[]));
        Self(reason)
    }
}

fn redact_config_message(message: &str, known_secrets: &[&str]) -> String {
    Redactor::new(
        known_secrets,
        KnownSecretPolicy::MinChars(MIN_KNOWN_SECRET_CHARS),
        ShapePolicy::Full,
    )
    .redact_diagnostic(message, MAX_REASON_CHARS)
}

impl fmt::Display for ConfigRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
#[path = "config_rejection_tests.rs"]
mod tests;
