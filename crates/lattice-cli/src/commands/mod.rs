// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

pub mod auth;
pub mod daemon;
pub mod im;
pub mod models;
pub mod run;
pub(crate) mod secret_input;
pub mod session;

pub(crate) fn store_diagnostic_hint(store: &lattice_local::StoreDiagnostic) -> Option<String> {
    use lattice_local::StoreDiagnostic;
    match store {
        StoreDiagnostic::UnsupportedVersion {
            found, supported, ..
        } if found < supported => Some(format!(
            "提示：会话库的格式版本为 {found}，比后台支持的版本 {supported} 旧。请执行 `lattice daemon restart`，然后按提示操作。"
        )),
        StoreDiagnostic::UnsupportedVersion {
            found, supported, ..
        } if found > supported => Some(format!(
            "提示：会话库的格式版本为 {found}，比后台支持的版本 {supported} 新。请安装支持格式版本 {found} 的 LATTICE。"
        )),
        _ => None,
    }
}

pub(crate) fn write_human_store_diagnostic(
    store: &lattice_local::StoreDiagnostic,
    err: &mut impl std::io::Write,
) -> std::io::Result<()> {
    if let Ok(raw) = serde_json::to_string(store) {
        writeln!(err, "{raw}")?;
    }
    if let Some(hint) = store_diagnostic_hint(store) {
        writeln!(err, "{hint}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_local::StoreDiagnostic;

    #[test]
    fn store_diagnostic_hint_cases() {
        let version = |found| StoreDiagnostic::UnsupportedVersion {
            path: "/tmp/lattice.redb".into(),
            table: "meta".into(),
            key: "store_format_version".into(),
            found,
            supported: 11,
        };
        for (store, expected) in [
            (
                version(10),
                Some(
                    "提示：会话库的格式版本为 10，比后台支持的版本 11 旧。请执行 `lattice daemon restart`，然后按提示操作。",
                ),
            ),
            (
                version(12),
                Some(
                    "提示：会话库的格式版本为 12，比后台支持的版本 11 新。请安装支持格式版本 12 的 LATTICE。",
                ),
            ),
            (version(11), None),
            (
                StoreDiagnostic::LegacyStores {
                    paths: vec!["/tmp/sessions.git".into()],
                },
                None,
            ),
            (
                StoreDiagnostic::Corruption {
                    table: "meta".into(),
                    key: "store_kind".into(),
                },
                None,
            ),
            (
                StoreDiagnostic::NotInitialized {
                    path: "/tmp/lattice.redb".into(),
                },
                None,
            ),
        ] {
            assert_eq!(
                store_diagnostic_hint(&store).as_deref(),
                expected,
                "库诊断提示不符：{store:?}"
            );
        }
    }
}
