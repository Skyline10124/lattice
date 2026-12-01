// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

pub mod auth;
pub mod daemon;
pub mod im;
pub mod models;
pub mod run;
pub(crate) mod secret_input;
pub mod session;

pub(crate) fn write_human_store_diagnostic(
    store: &lattice_local::StoreDiagnostic,
    err: &mut impl std::io::Write,
) -> std::io::Result<()> {
    if let Ok(raw) = serde_json::to_string(store) {
        writeln!(err, "{raw}")?;
    }
    if let Some(hint) = lattice_local::store_diagnostic_hint(store) {
        writeln!(err, "{hint}")?;
    }
    Ok(())
}
