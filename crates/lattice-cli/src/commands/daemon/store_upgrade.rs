// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 重启与安装共用的会话库格式查询、确认、升级与结果报告。

use lattice_local::{
    LocalClient, LocalError, LocalErrorKind, StateLayout, StoreDiagnostic, StoreFormatStatus,
    StoreHardCutInfo, StoreNoMigrationPathInfo, StoreNoMigrationReason, StoreUpgradeFailureStage,
    StoreUpgradePlan, StoreUpgradeResult,
};
use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

pub(super) async fn check_and_upgrade_store(state_root: &Path, upgrade_store: bool) -> ExitCode {
    let client = LocalClient::new(StateLayout::in_state_root(state_root));
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    run_store_upgrade_flow(
        &client,
        state_root,
        upgrade_store,
        interactive,
        &mut io::BufReader::new(io::stdin()),
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

// 测试注入终端状态与输入输出流，生产入口与测试共用完整流程。
async fn run_store_upgrade_flow<R: BufRead, WOut: Write, WErr: Write>(
    client: &LocalClient,
    state_root: &Path,
    upgrade_store: bool,
    interactive: bool,
    input: &mut R,
    out: &mut WOut,
    err: &mut WErr,
) -> ExitCode {
    let status = match client.store_format().await {
        Ok(status) => status,
        Err(error) => {
            report_query_error(&error, err);
            return ExitCode::FAILURE;
        }
    };
    let store_path = StateLayout::in_state_root(state_root)
        .lattice_root()
        .join("lattice.redb");
    let plan = match status {
        StoreFormatStatus::NotInitialized | StoreFormatStatus::Current { .. } => {
            return ExitCode::SUCCESS;
        }
        StoreFormatStatus::HardCut { info } => {
            report_hard_cut(&store_path, &info, err);
            return ExitCode::FAILURE;
        }
        StoreFormatStatus::NoMigrationPath { info } => {
            report_no_migration_path(&store_path, &info, err);
            return ExitCode::FAILURE;
        }
        StoreFormatStatus::UpgradeAvailable { plan } => plan,
    };
    if !upgrade_store {
        if !interactive {
            write_upgrade_plan(&plan, false, err);
            let _ = writeln!(
                err,
                "由于不在终端中运行，会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。"
            );
            write_retry_guidance("升级", err);
            return ExitCode::FAILURE;
        }
        match confirm_upgrade_in_terminal(&plan, input, err) {
            Ok(true) => {}
            Ok(false) => {
                let _ = writeln!(
                    err,
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。"
                );
                write_retry_guidance("升级", err);
                return ExitCode::FAILURE;
            }
            Err(error) => {
                let _ = writeln!(
                    err,
                    "错误：无法读取你的回答，会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。"
                );
                write_retry_guidance("升级", err);
                let _ = writeln!(err, "详细信息：{error}");
                return ExitCode::FAILURE;
            }
        }
    }
    execute_upgrade(client, &store_path, &plan, out, err).await
}

fn write_paths(label: &str, paths: &[PathBuf], out: &mut impl Write) {
    if !paths.is_empty() {
        let _ = writeln!(out, "{label}：");
        for path in paths {
            let _ = writeln!(out, "  {}", path.display());
        }
    }
}

fn write_upgrade_plan(plan: &StoreUpgradePlan, terminal: bool, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "会话库需要从版本 {} 升级到版本 {}。",
        plan.from_version, plan.to_version
    );
    if terminal {
        let _ = writeln!(err, "升级后，旧版本的 LATTICE 将无法读取这个会话库。");
    }
    let _ = writeln!(
        err,
        "升级前会先保存一份副本：{}",
        plan.backup_path.display()
    );
    write_paths("升级成功后，将删除以下旧副本", &plan.old_backups, err);
}

fn write_retry_guidance(action: &str, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "若要{action}，请加上 `--upgrade-store` 重新执行这条命令。"
    );
}

fn confirm_upgrade_in_terminal(
    plan: &StoreUpgradePlan,
    input: &mut impl BufRead,
    err: &mut impl Write,
) -> io::Result<bool> {
    write_upgrade_plan(plan, true, err);
    let _ = write!(err, "要现在升级会话库吗？[y/N] ");
    let _ = err.flush();
    let mut buf = Vec::new();
    match input.take(256).read_until(b'\n', &mut buf) {
        Ok(0) => {
            let _ = writeln!(err);
            Ok(false)
        }
        Ok(_) => Ok(std::str::from_utf8(&buf).is_ok_and(parse_upgrade_confirmation)),
        Err(error) => {
            let _ = writeln!(err);
            Err(error)
        }
    }
}

fn parse_upgrade_confirmation(raw: &str) -> bool {
    ["y", "yes", "y\n", "yes\n", "y\r\n", "yes\r\n"]
        .iter()
        .any(|answer| raw.eq_ignore_ascii_case(answer))
}

async fn execute_upgrade(
    client: &LocalClient,
    store_path: &Path,
    plan: &StoreUpgradePlan,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match client.upgrade_store().await {
        Ok(result) => report_upgrade_result(store_path, &result, out, err),
        Err(error) if error.kind == LocalErrorKind::Transport => {
            requery_after_lost_receipt(client, store_path, plan, &error, out, err).await
        }
        Err(error) => {
            report_upgrade_error(plan, &error, err);
            ExitCode::FAILURE
        }
    }
}

fn write_archive_guidance(store_path: &Path, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "会话库保持原样，但这个版本的 LATTICE 无法读取其中的会话。"
    );
    let _ = writeln!(
        err,
        "若要开始使用新的会话库，请将 {} 重命名或移到其他位置。新名称请勿采用 `lattice.redb.v<版本号>.bak` 的形式，否则以后升级时，它会被当作旧副本自动删除。",
        store_path.display()
    );
    let _ = writeln!(
        err,
        "下次新建会话时，LATTICE 会自动创建新的会话库，无需重启后台。"
    );
}

fn report_hard_cut(store_path: &Path, info: &StoreHardCutInfo, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "错误：无法将会话库从版本 {} 升级到版本 {}，因为版本 {} 的格式改动无法自动转换：{}。",
        info.from_version, info.to_version, info.cut_version, info.reason
    );
    write_archive_guidance(store_path, err);
}

fn report_no_migration_path(
    store_path: &Path,
    info: &StoreNoMigrationPathInfo,
    err: &mut impl Write,
) {
    match info.reason {
        StoreNoMigrationReason::BelowRetentionFloor { min_version } => {
            let _ = writeln!(
                err,
                "错误：无法升级会话库。它的格式版本为 {}，LATTICE 只能升级版本 {min_version} 及以后的会话库。",
                info.found_version
            );
            write_archive_guidance(store_path, err);
        }
        StoreNoMigrationReason::NewerThanSupported => {
            let _ = writeln!(
                err,
                "错误：无法使用会话库。它的格式版本为 {}，比这个版本的 LATTICE 支持的版本 {} 更新。",
                info.found_version, info.supported_version
            );
            let _ = writeln!(
                err,
                "会话库保持原样。若要继续使用，请安装支持格式版本 {} 的 LATTICE。",
                info.found_version
            );
        }
    }
}

fn stage_label(stage: StoreUpgradeFailureStage) -> &'static str {
    match stage {
        StoreUpgradeFailureStage::Backup => "保存副本",
        StoreUpgradeFailureStage::PrepareTransaction => "准备升级",
        StoreUpgradeFailureStage::Transform => "转换会话数据",
        StoreUpgradeFailureStage::Validate => "检查升级结果",
    }
}

// 升级流程中的诊断只保留原始 JSON，避免再次引导用户执行同一升级命令。
fn write_store_diagnostic(store: Option<&StoreDiagnostic>, err: &mut impl Write) {
    if let Some(store) = store
        && let Ok(raw) = serde_json::to_string(store)
    {
        let _ = writeln!(err, "{raw}");
    }
}

fn report_upgrade_result(
    store_path: &Path,
    result: &StoreUpgradeResult,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match result {
        StoreUpgradeResult::Upgraded { report } => {
            let _ = writeln!(
                out,
                "会话库已从版本 {} 升级到版本 {}。",
                report.from_version, report.to_version
            );
            let _ = writeln!(
                out,
                "升级前的副本已保存到：{}",
                report.backup_path.display()
            );
            write_paths("已删除以下旧副本", &report.removed_old_backups, out);
            if !report.cleanup_warnings.is_empty() {
                let _ = writeln!(
                    err,
                    "警告：会话库已升级，但以下旧副本未能删除，你可以手动删除它们："
                );
                for warning in &report.cleanup_warnings {
                    let _ = writeln!(err, "  {}：{}", warning.path.display(), warning.reason);
                }
            }
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::AlreadyCurrent { .. } => {
            let _ = writeln!(out, "会话库已是最新格式，无需升级。");
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::HardCut { info } => {
            report_hard_cut(store_path, info, err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::NoMigrationPath { info } => {
            report_no_migration_path(store_path, info, err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::BeforeCommitFailed {
            from_version,
            to_version,
            failed_version,
            stage,
            backup_path,
            reason,
            store,
        } => {
            let _ = writeln!(
                err,
                "错误：无法将会话库从版本 {from_version} 升级到版本 {to_version}。会话库和已有的副本都保持原样。"
            );
            let _ = writeln!(
                err,
                "出错的步骤：{}，版本 {failed_version}",
                stage_label(*stage)
            );
            if let Some(path) = backup_path {
                let _ = writeln!(err, "本次保存的副本：{}", path.display());
            }
            let _ = writeln!(err, "详细信息：{reason}");
            write_store_diagnostic(store.as_deref(), err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::CommitVerifiedUpgraded {
            from_version,
            to_version,
            backup_path,
        } => {
            let _ = writeln!(
                out,
                "会话库已从版本 {from_version} 升级到版本 {to_version}。"
            );
            let _ = writeln!(out, "升级前的副本已保存到：{}", backup_path.display());
            let _ = writeln!(out, "由于升级过程中出现错误，更早的副本都已保留。");
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::CommitVerifiedNotUpgraded {
            from_version,
            backup_path,
            ..
        } => {
            let _ = writeln!(
                err,
                "错误：会话库未能升级，仍是版本 {from_version}，保持原样。"
            );
            let _ = writeln!(err, "升级前的副本已保存到：{}", backup_path.display());
            write_retry_guidance("再次尝试", err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::CommitOutcomeUnknown {
            from_version,
            to_version,
            backup_path,
            reason,
            store,
        } => {
            let _ = writeln!(
                err,
                "错误：无法确认会话库是否已从版本 {from_version} 升级到版本 {to_version}。所有副本都已保留。"
            );
            let _ = writeln!(err, "升级前的副本已保存到：{}", backup_path.display());
            let _ = writeln!(
                err,
                "请排查原因，然后执行 `lattice daemon restart`，确认会话库是否已升级。"
            );
            let _ = writeln!(err, "详细信息：{reason}");
            write_store_diagnostic(store.as_deref(), err);
            ExitCode::FAILURE
        }
    }
}

async fn requery_after_lost_receipt(
    client: &LocalClient,
    store_path: &Path,
    plan: &StoreUpgradePlan,
    upgrade_error: &LocalError,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match client.store_format().await {
        Ok(StoreFormatStatus::Current { version }) => {
            let _ = writeln!(
                out,
                "与后台的连接已中断，但会话库已从版本 {} 升级到版本 {version}。",
                plan.from_version
            );
            let _ = writeln!(out, "升级前的副本已保存到：{}", plan.backup_path.display());
            return ExitCode::SUCCESS;
        }
        Ok(StoreFormatStatus::UpgradeAvailable { plan: current }) => {
            let _ = writeln!(
                err,
                "错误：与后台的连接已中断，会话库未升级，仍是版本 {}。",
                current.from_version
            );
            write_retry_guidance("再次尝试", err);
        }
        Ok(StoreFormatStatus::HardCut { info }) => {
            let _ = writeln!(err, "与后台的连接已中断，会话库未升级。");
            report_hard_cut(store_path, &info, err);
        }
        Ok(StoreFormatStatus::NoMigrationPath {
            info:
                info @ StoreNoMigrationPathInfo {
                    reason: StoreNoMigrationReason::BelowRetentionFloor { .. },
                    ..
                },
        }) => {
            let _ = writeln!(err, "与后台的连接已中断，会话库未升级。");
            report_no_migration_path(store_path, &info, err);
        }
        Ok(StoreFormatStatus::NotInitialized) => {
            report_abnormal_requery("找不到会话库", plan, upgrade_error, err);
        }
        Ok(StoreFormatStatus::NoMigrationPath { info }) => {
            let abnormal = format!(
                "会话库的格式版本为 {}，比这个版本的 LATTICE 支持的版本 {} 更新",
                info.found_version, info.supported_version
            );
            report_abnormal_requery(&abnormal, plan, upgrade_error, err);
        }
        Err(error) => {
            let _ = writeln!(err, "错误：与后台的连接已中断，无法确认会话库是否已升级。");
            let _ = writeln!(
                err,
                "升级前的副本可能已保存到：{}",
                plan.backup_path.display()
            );
            let _ = writeln!(
                err,
                "请等后台恢复，然后执行 `lattice daemon restart`，确认会话库是否已升级。"
            );
            let _ = writeln!(
                err,
                "详细信息：{}；{}",
                upgrade_error.message, error.message
            );
            write_store_diagnostic(error.store.as_deref(), err);
        }
    }
    ExitCode::FAILURE
}

fn report_abnormal_requery(
    abnormal: &str,
    plan: &StoreUpgradePlan,
    upgrade_error: &LocalError,
    err: &mut impl Write,
) {
    let _ = writeln!(
        err,
        "错误：与后台的连接已中断，无法确认会话库是否已升级。{abnormal}。"
    );
    let _ = writeln!(
        err,
        "升级前的副本可能已保存到：{}",
        plan.backup_path.display()
    );
    let _ = writeln!(err, "请先检查会话库，再继续操作。");
    let _ = writeln!(err, "详细信息：{}", upgrade_error.message);
}

fn report_query_error(error: &LocalError, err: &mut impl Write) {
    let _ = writeln!(err, "错误：无法检查会话库格式。");
    let _ = writeln!(err, "详细信息：{}", error.message);
    write_store_diagnostic(error.store.as_deref(), err);
}

fn report_upgrade_error(plan: &StoreUpgradePlan, error: &LocalError, err: &mut impl Write) {
    if error.recovery.is_some() {
        let _ = writeln!(err, "错误：无法确认会话库是否已升级。");
        let _ = writeln!(
            err,
            "升级前的副本可能已保存到：{}",
            plan.backup_path.display()
        );
        let _ = writeln!(
            err,
            "请检查后台状态，然后执行 `lattice daemon restart`，确认会话库是否已升级。"
        );
    } else {
        let _ = writeln!(err, "错误：无法升级会话库。");
    }
    let _ = writeln!(err, "详细信息：{}", error.message);
    write_store_diagnostic(error.store.as_deref(), err);
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_local::{
        LocalError, LocalErrorKind, RecoveryCause, StoreBackupCleanupWarning, StoreDiagnostic,
        StoreFormatStatus, StoreHardCutInfo, StoreNoMigrationPathInfo, StoreNoMigrationReason,
        StoreUpgradeFailureStage, StoreUpgradePlan, StoreUpgradeReport, StoreUpgradeResult,
    };
    use serde_json::{Value, json};
    use std::{fs, io::Read, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BACKUP: &str = "/tmp/lattice.redb.v11.bak";
    const OLD1: &str = "/tmp/lattice.redb.v9.bak";
    const OLD2: &str = "/tmp/lattice.redb.v10.bak";
    const QUERY: &[&str] = &["store_format"];
    const UPGRADE: &[&str] = &["store_format", "upgrade_store"];
    const REQUERY: &[&str] = &["store_format", "upgrade_store", "store_format"];

    fn plan() -> StoreUpgradePlan {
        StoreUpgradePlan {
            from_version: 11,
            to_version: 12,
            backup_path: BACKUP.into(),
            old_backups: vec![],
        }
    }
    fn hard_cut() -> StoreHardCutInfo {
        StoreHardCutInfo {
            from_version: 11,
            to_version: 13,
            cut_version: 13,
            reason: "不可逆硬切".into(),
        }
    }
    fn below() -> StoreNoMigrationPathInfo {
        StoreNoMigrationPathInfo {
            found_version: 10,
            supported_version: 11,
            reason: StoreNoMigrationReason::BelowRetentionFloor { min_version: 11 },
        }
    }
    fn newer(found: u32, supported: u32) -> StoreNoMigrationPathInfo {
        StoreNoMigrationPathInfo {
            found_version: found,
            supported_version: supported,
            reason: StoreNoMigrationReason::NewerThanSupported,
        }
    }
    fn upgraded() -> StoreUpgradeReport {
        StoreUpgradeReport {
            from_version: 11,
            to_version: 12,
            backup_path: BACKUP.into(),
            removed_old_backups: vec![],
            cleanup_warnings: vec![],
        }
    }
    fn corruption() -> StoreDiagnostic {
        StoreDiagnostic::Corruption {
            table: "nodes".into(),
            key: "坏键".into(),
        }
    }
    fn legacy() -> StoreDiagnostic {
        StoreDiagnostic::LegacyStores {
            paths: vec!["/tmp/sessions.git".into(), "/tmp/invocations.git".into()],
        }
    }
    fn format_reply(status: StoreFormatStatus) -> Option<Value> {
        Some(json!({"response":"store_format", "value":status}))
    }
    fn upgrade_reply(result: StoreUpgradeResult) -> Option<Value> {
        Some(json!({"response":"upgrade_store", "value":result}))
    }
    fn error_reply(error: LocalError) -> Option<Value> {
        Some(json!({"response":"error", "value":error}))
    }
    fn available() -> Option<Value> {
        format_reply(StoreFormatStatus::UpgradeAvailable { plan: plan() })
    }

    enum Input {
        Bytes(&'static [u8]),
        Failed,
        Forbidden,
    }
    impl Read for Input {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = self.fill_buf()?;
            let count = bytes.len().min(buf.len());
            buf[..count].copy_from_slice(&bytes[..count]);
            self.consume(count);
            Ok(count)
        }
    }
    impl BufRead for Input {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            match self {
                Self::Bytes(bytes) => Ok(bytes),
                Self::Failed => Err(io::Error::other("模拟读取失败")),
                Self::Forbidden => panic!("此用例不应读取确认输入"),
            }
        }
        fn consume(&mut self, amount: usize) {
            if let Self::Bytes(bytes) = self {
                *bytes = &bytes[amount..];
            }
        }
    }

    struct Case {
        name: &'static str,
        replies: Vec<Option<Value>>,
        expected_ops: &'static [&'static str],
        code: u8,
        out: Vec<String>,
        err: Vec<String>,
        absent: Vec<&'static str>,
        interactive: bool,
        upgrade_store: bool,
        input: Input,
        close_after_replies: bool,
        archive: bool,
    }
    impl Case {
        fn new(
            name: &'static str,
            replies: Vec<Option<Value>>,
            expected_ops: &'static [&'static str],
            code: u8,
            out: &[&str],
            err: &[&str],
        ) -> Self {
            Self {
                name,
                replies,
                expected_ops,
                code,
                out: out.iter().map(|s| (*s).into()).collect(),
                err: err.iter().map(|s| (*s).into()).collect(),
                absent: vec!["[y/N]  "],
                interactive: false,
                upgrade_store: true,
                input: Input::Forbidden,
                close_after_replies: false,
                archive: false,
            }
        }
    }

    async fn check_case(mut case: Case) {
        let temp = tempfile::Builder::new()
            .prefix("ltc-upg-")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = StateLayout::in_state_root(temp.path());
        let local = layout.lattice_root().join("local");
        fs::create_dir_all(&local).unwrap();
        for path in [temp.path(), layout.lattice_root(), local.as_path()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = local.join("api.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let (done, mut done_rx) = tokio::sync::oneshot::channel();
        let replies = case.replies;
        let close_after_replies = case.close_after_replies;
        let server = tokio::spawn(async move {
            let mut replies = replies.into_iter();
            let mut operations = Vec::new();
            loop {
                let (mut stream, _) = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap(),
                    _ = &mut done_rx => break,
                };
                let mut magic = [0; 8];
                stream.read_exact(&mut magic).await.unwrap();
                assert_eq!(
                    &magic,
                    lattice_local::test_support::FRAME_MAGIC,
                    "请求魔数应匹配当前协议"
                );
                let length = stream.read_u32().await.unwrap();
                let mut body = vec![0; length as usize];
                stream.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                operations.push(request["operation"].as_str().unwrap().to_owned());
                if let Some(reply) = replies.next().expect("收到计划外请求") {
                    let frame = serde_json::to_vec(&json!({"message_id":0, "offset":0, "json_fragment":reply.to_string(), "complete":true})).unwrap();
                    stream.write_all(&magic).await.unwrap();
                    stream.write_u32(frame.len() as u32).await.unwrap();
                    stream.write_all(&frame).await.unwrap();
                }
                if close_after_replies && replies.len() == 0 {
                    drop(listener);
                    break;
                }
            }
            assert_eq!(replies.len(), 0, "应消费全部预期响应");
            operations
        });
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = tokio::time::timeout(
            Duration::from_secs(3),
            run_store_upgrade_flow(
                &LocalClient::new(layout.clone()),
                temp.path(),
                case.upgrade_store,
                case.interactive,
                &mut case.input,
                &mut out,
                &mut err,
            ),
        )
        .await
        .expect("升级流程超时");
        let _ = done.send(());
        let operations = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("假后台未退出")
            .unwrap();
        assert_eq!(operations, case.expected_ops, "请求序列不符：{}", case.name);
        assert_eq!(code, ExitCode::from(case.code), "退出码不符：{}", case.name);
        for (bytes, expected, stream) in [(out, case.out, "stdout"), (err, case.err, "stderr")] {
            let text = String::from_utf8(bytes).unwrap();
            assert!(
                !text
                    .lines()
                    .any(|line| line.trim() == "无" || line.trim_end().ends_with("：无")),
                "空列表不应显示无占位行：{text}"
            );
            if expected.is_empty() {
                assert!(text.is_empty(), "{} 的 {stream} 应为空：{text}", case.name);
            }
            if case.name == "重查传输错误" && stream == "stderr" {
                assert_eq!(text, expected.concat(), "重查传输错误应逐字输出四行报告");
            }
            for snippet in expected {
                assert!(
                    text.contains(&snippet),
                    "{} 的 {stream} 缺少 {snippet:?}：{text}",
                    case.name
                );
            }
            for snippet in &case.absent {
                assert!(
                    !text.contains(snippet),
                    "{} 的 {stream} 不应含 {snippet:?}：{text}",
                    case.name
                );
            }
            if case.archive && stream == "stderr" {
                for snippet in [
                    layout
                        .lattice_root()
                        .join("lattice.redb")
                        .display()
                        .to_string(),
                    "会话库保持原样，但这个版本的 LATTICE 无法读取其中的会话。".into(),
                    "lattice.redb.v<版本号>.bak".into(),
                    "无需重启后台".into(),
                ] {
                    assert!(text.contains(&snippet), "归档说明缺少 {snippet:?}：{text}");
                }
            }
        }
    }

    #[tokio::test]
    async fn store_format_non_upgrade_statuses() {
        for (name, status, code, snippets, archive) in [
            (
                "未初始化",
                StoreFormatStatus::NotInitialized,
                0,
                vec![],
                false,
            ),
            (
                "当前格式",
                StoreFormatStatus::Current { version: 11 },
                0,
                vec![],
                false,
            ),
            (
                "硬切",
                StoreFormatStatus::HardCut { info: hard_cut() },
                1,
                vec![
                    "11",
                    "13",
                    "不可逆",
                    "会话库保持原样，但这个版本的 LATTICE 无法读取其中的会话。",
                ],
                true,
            ),
            (
                "低于起点",
                StoreFormatStatus::NoMigrationPath { info: below() },
                1,
                vec!["10", "11", "LATTICE 只能升级版本 11 及以后的会话库。"],
                true,
            ),
            (
                "高于支持版本",
                StoreFormatStatus::NoMigrationPath {
                    info: newer(12, 11),
                },
                1,
                vec![
                    "12",
                    "11",
                    "比这个版本的 LATTICE 支持的版本 11 更新。",
                    "若要继续使用，请安装支持格式版本 12 的 LATTICE。",
                ],
                false,
            ),
        ] {
            let mut case = Case::new(
                name,
                vec![format_reply(status)],
                QUERY,
                code,
                &[],
                &snippets,
            );
            case.archive = archive;
            if name == "高于支持版本" {
                case.absent.push("若要开始使用新的会话库");
            }
            check_case(case).await;
        }
    }

    #[test]
    fn parse_upgrade_confirmation_cases() {
        for (raw, expected) in [
            ("y", true),
            ("Y", true),
            ("yes", true),
            ("YES", true),
            ("Yes", true),
            ("y\n", true),
            ("yes\r\n", true),
            ("  y \r\n", false),
            ("\tyes\n", false),
            ("", false),
            ("   ", false),
            ("\n", false),
            ("n", false),
            ("N", false),
            ("no", false),
            ("NO", false),
            ("yep", false),
            ("true", false),
            ("1", false),
            ("是", false),
            ("y n", false),
        ] {
            assert_eq!(
                parse_upgrade_confirmation(raw),
                expected,
                "确认解析不符：{raw:?}"
            );
        }
    }

    #[test]
    fn terminal_confirmation_rejects_truncated_affirmative_prefix() {
        let reply = format!("y{}no\n", " ".repeat(255));
        let mut input = reply.as_bytes();
        let mut err = Vec::new();
        assert!(
            !confirm_upgrade_in_terminal(&plan(), &mut input, &mut err).unwrap(),
            "被截断的肯定前缀不得视为用户确认"
        );
    }

    #[tokio::test]
    async fn upgrade_available_confirmation_matrix() {
        for (name, interactive, flag, input, old, confirmed, snippets) in [
            (
                "终端 y",
                true,
                false,
                Input::Bytes(b"y\n"),
                false,
                true,
                vec![
                    "会话库需要从版本 11 升级到版本 12。\n升级后，旧版本的 LATTICE 将无法读取这个会话库。\n升级前会先保存一份副本：/tmp/lattice.redb.v11.bak\n要现在升级会话库吗？[y/N] ",
                ],
            ),
            (
                "终端 YES",
                true,
                false,
                Input::Bytes(b"YES\r\n"),
                true,
                true,
                vec![
                    "升级成功后，将删除以下旧副本：\n  /tmp/lattice.redb.v9.bak\n  /tmp/lattice.redb.v10.bak\n要现在升级会话库吗？[y/N] ",
                ],
            ),
            (
                "回车",
                true,
                false,
                Input::Bytes(b"\n"),
                false,
                false,
                vec![
                    "要现在升级会话库吗？[y/N] ",
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                    "若要升级，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
            ),
            (
                "拒绝 n",
                true,
                false,
                Input::Bytes(b"n\n"),
                false,
                false,
                vec![
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                    "若要升级，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
            ),
            (
                "其他词",
                true,
                false,
                Input::Bytes(b"other\n"),
                false,
                false,
                vec![
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                    "若要升级，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
            ),
            (
                "非法 UTF-8",
                true,
                false,
                Input::Bytes(b"\xff\n"),
                false,
                false,
                vec![
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                ],
            ),
            (
                "EOF",
                true,
                false,
                Input::Bytes(b""),
                false,
                false,
                vec![
                    "要现在升级会话库吗？[y/N] \n会话库未升级，保持原样。",
                    "--upgrade-store",
                ],
            ),
            (
                "读入失败",
                true,
                false,
                Input::Failed,
                false,
                false,
                vec![
                    "错误：无法读取你的回答，会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "详细信息：模拟读取失败",
                    "会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                ],
            ),
            (
                "非终端 restart",
                false,
                false,
                Input::Bytes(b"y\n"),
                false,
                false,
                vec![
                    "11",
                    "12",
                    BACKUP,
                    "由于不在终端中运行，会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                    "若要升级，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
            ),
            (
                "非终端 install",
                false,
                false,
                Input::Bytes(b"y\n"),
                true,
                false,
                vec![
                    "11",
                    "12",
                    BACKUP,
                    OLD1,
                    OLD2,
                    "由于不在终端中运行，会话库未升级，保持原样。后台已在运行，但在升级之前，无法使用其中的会话。",
                    "--upgrade-store",
                    "若要升级，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
            ),
            (
                "终端显式标志",
                true,
                true,
                Input::Forbidden,
                false,
                true,
                vec![],
            ),
            (
                "非终端显式标志",
                false,
                true,
                Input::Forbidden,
                false,
                true,
                vec![],
            ),
        ] {
            let mut plan = plan();
            if old {
                plan.old_backups = vec![OLD1.into(), OLD2.into()];
            }
            let mut replies = vec![format_reply(StoreFormatStatus::UpgradeAvailable { plan })];
            if confirmed {
                replies.push(upgrade_reply(StoreUpgradeResult::Upgraded {
                    report: upgraded(),
                }));
            }
            let mut case = Case::new(
                name,
                replies,
                if confirmed { UPGRADE } else { QUERY },
                if confirmed { 0 } else { 1 },
                if confirmed {
                    &["会话库已从版本 11 升级到版本 12。", BACKUP]
                } else {
                    &[]
                },
                &snippets,
            );
            case.interactive = interactive;
            case.upgrade_store = flag;
            case.input = input;
            if !interactive || flag {
                case.absent.push("要现在升级会话库吗？[y/N] ");
                case.absent
                    .push("升级后，旧版本的 LATTICE 将无法读取这个会话库。");
            }
            if !old {
                case.absent.push("升级成功后，将删除以下旧副本：");
            }
            case.absent.push("已删除以下旧副本：");
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn upgrade_store_result_matrix() {
        let mut removed = upgraded();
        removed.removed_old_backups.push(OLD1.into());
        let mut warned = upgraded();
        warned.cleanup_warnings.push(StoreBackupCleanupWarning {
            path: OLD1.into(),
            reason: "权限不足".into(),
        });
        let mut rows = vec![
            (
                "成功无旧副本",
                StoreUpgradeResult::Upgraded { report: upgraded() },
                0,
                vec![
                    "会话库已从版本 11 升级到版本 12。\n升级前的副本已保存到：/tmp/lattice.redb.v11.bak\n",
                ],
                vec![],
                false,
            ),
            (
                "成功有旧副本",
                StoreUpgradeResult::Upgraded { report: removed },
                0,
                vec![
                    "会话库已从版本 11 升级到版本 12。\n升级前的副本已保存到：/tmp/lattice.redb.v11.bak\n已删除以下旧副本：\n  /tmp/lattice.redb.v9.bak\n",
                ],
                vec![],
                false,
            ),
            (
                "清理告警",
                StoreUpgradeResult::Upgraded { report: warned },
                0,
                vec![
                    "会话库已从版本 11 升级到版本 12。\n升级前的副本已保存到：/tmp/lattice.redb.v11.bak\n",
                ],
                vec![
                    "警告：会话库已升级，但以下旧副本未能删除，你可以手动删除它们：\n  /tmp/lattice.redb.v9.bak：权限不足\n",
                ],
                false,
            ),
            (
                "已是当前格式",
                StoreUpgradeResult::AlreadyCurrent { version: 12 },
                0,
                vec!["会话库已是最新格式，无需升级。"],
                vec![],
                false,
            ),
            (
                "期间变为硬切",
                StoreUpgradeResult::HardCut { info: hard_cut() },
                1,
                vec![],
                vec!["不可逆硬切"],
                true,
            ),
            (
                "期间低于起点",
                StoreUpgradeResult::NoMigrationPath { info: below() },
                1,
                vec![],
                vec!["LATTICE 只能升级版本 11 及以后的会话库。"],
                true,
            ),
            (
                "期间高于支持版本",
                StoreUpgradeResult::NoMigrationPath {
                    info: newer(13, 12),
                },
                1,
                vec![],
                vec!["请安装支持格式版本 13 的 LATTICE。"],
                false,
            ),
            (
                "核对已升级",
                StoreUpgradeResult::CommitVerifiedUpgraded {
                    from_version: 11,
                    to_version: 12,
                    backup_path: BACKUP.into(),
                },
                0,
                vec![
                    "会话库已从版本 11 升级到版本 12。\n升级前的副本已保存到：/tmp/lattice.redb.v11.bak\n由于升级过程中出现错误，更早的副本都已保留。\n",
                ],
                vec![],
                false,
            ),
            (
                "核对未升级",
                StoreUpgradeResult::CommitVerifiedNotUpgraded {
                    from_version: 11,
                    to_version: 12,
                    backup_path: BACKUP.into(),
                },
                1,
                vec![],
                vec![
                    "错误：会话库未能升级，仍是版本 11，保持原样。",
                    BACKUP,
                    "若要再次尝试，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
                false,
            ),
            (
                "结果未知",
                StoreUpgradeResult::CommitOutcomeUnknown {
                    from_version: 11,
                    to_version: 12,
                    backup_path: BACKUP.into(),
                    reason: "核对失败".into(),
                    store: Some(Box::new(corruption())),
                },
                1,
                vec![],
                vec![
                    "无法确认会话库是否已",
                    "详细信息：核对失败\n",
                    "请排查原因，然后执行 `lattice daemon restart`，确认会话库是否已升级。\n",
                    BACKUP,
                    "\"type\":\"corruption\"",
                    "坏键",
                ],
                false,
            ),
        ];
        for (stage, label, backup, store) in [
            (StoreUpgradeFailureStage::Backup, "保存副本", None, None),
            (
                StoreUpgradeFailureStage::PrepareTransaction,
                "准备升级",
                Some(PathBuf::from(BACKUP)),
                None,
            ),
            (
                StoreUpgradeFailureStage::Transform,
                "转换会话数据",
                Some(BACKUP.into()),
                None,
            ),
            (
                StoreUpgradeFailureStage::Validate,
                "检查升级结果",
                Some(BACKUP.into()),
                Some(Box::new(corruption())),
            ),
        ] {
            let mut snippets = vec![
                "错误：无法将会话库从版本 11 升级到版本 12。会话库和已有的副本都保持原样。\n出错的步骤：",
                "版本 12",
                label,
                "详细信息：模拟提交前失败\n",
            ];
            if backup.is_some() {
                snippets.push(BACKUP);
            }
            if store.is_some() {
                snippets.extend(["\"type\":\"corruption\"", "坏键"]);
            }
            rows.push((
                label,
                StoreUpgradeResult::BeforeCommitFailed {
                    from_version: 11,
                    to_version: 12,
                    failed_version: 12,
                    stage,
                    backup_path: backup,
                    reason: "模拟提交前失败".into(),
                    store,
                },
                1,
                vec![],
                snippets,
                false,
            ));
        }
        for (name, result, code, out, err, archive) in rows {
            let mut case = Case::new(
                name,
                vec![available(), upgrade_reply(result)],
                UPGRADE,
                code,
                &out,
                &err,
            );
            case.archive = archive;
            if name != "结果未知" {
                case.absent.push("lattice daemon restart");
            }
            if name == "成功无旧副本" || name == "清理告警" {
                case.absent.push("已删除以下旧副本：");
            }
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn upgrade_receipt_loss_requery_matrix() {
        let upgrade_error = "后台未回写响应即关闭了连接；若仍有较旧版本的后台在运行，请执行 `systemctl --user stop lattice` 后执行 `lattice daemon start`；未受服务托管的遗留后台需先手动结束";
        let transport_error_report = format!(
            "错误：与后台的连接已中断，无法确认会话库是否已升级。\n升级前的副本可能已保存到：{BACKUP}\n请等后台恢复，然后执行 `lattice daemon restart`，确认会话库是否已升级。\n详细信息：{upgrade_error}；模拟重查传输失败\n"
        );
        for (name, reply, code, out, err, archive, close) in [
            (
                "重查当前格式",
                format_reply(StoreFormatStatus::Current { version: 12 }),
                0,
                vec![
                    "与后台的连接已中断，但会话库已从版本 11 升级到版本 12。\n升级前的副本已保存到：/tmp/lattice.redb.v11.bak\n",
                ],
                vec![],
                false,
                false,
            ),
            (
                "重查可升级",
                available(),
                1,
                vec![],
                vec![
                    "错误：与后台的连接已中断，会话库未升级，仍是版本 11。",
                    "若要再次尝试，请加上 `--upgrade-store` 重新执行这条命令。",
                ],
                false,
                false,
            ),
            (
                "重查硬切",
                format_reply(StoreFormatStatus::HardCut { info: hard_cut() }),
                1,
                vec![],
                vec![
                    "与后台的连接已中断，会话库未升级。\n错误：无法将会话库从版本 11 升级到版本 13",
                    "格式改动无法自动转换：不可逆硬切。",
                ],
                true,
                false,
            ),
            (
                "重查低于起点",
                format_reply(StoreFormatStatus::NoMigrationPath { info: below() }),
                1,
                vec![],
                vec!["与后台的连接已中断，会话库未升级。\n错误：无法升级会话库。"],
                true,
                false,
            ),
            (
                "重查未初始化",
                format_reply(StoreFormatStatus::NotInitialized),
                1,
                vec![],
                vec![
                    "错误：与后台的连接已中断，无法确认会话库是否已升级。找不到会话库。\n升级前的副本可能已保存到：/tmp/lattice.redb.v11.bak\n请先检查会话库，再继续操作。\n详细信息：后台未回写响应即关闭了连接",
                ],
                false,
                false,
            ),
            (
                "重查高于支持版本",
                format_reply(StoreFormatStatus::NoMigrationPath {
                    info: newer(13, 12),
                }),
                1,
                vec![],
                vec![
                    "错误：与后台的连接已中断，无法确认会话库是否已升级。会话库的格式版本为 13，比这个版本的 LATTICE 支持的版本 12 更新。\n升级前的副本可能已保存到：/tmp/lattice.redb.v11.bak\n请先检查会话库，再继续操作。\n详细信息：后台未回写响应即关闭了连接",
                ],
                false,
                false,
            ),
            (
                "重查恢复错误",
                error_reply(LocalError::recovery(RecoveryCause::WorkerFailed)),
                1,
                vec![],
                vec![
                    "无法确认会话库是否已",
                    "session store recovery required",
                    BACKUP,
                ],
                false,
                false,
            ),
            (
                "重查传输错误",
                error_reply(LocalError::new(
                    LocalErrorKind::Transport,
                    "模拟重查传输失败",
                )),
                1,
                vec![],
                vec![transport_error_report.as_str()],
                false,
                false,
            ),
            (
                "后台停止",
                None,
                1,
                vec![],
                vec!["无法确认会话库是否已", BACKUP],
                false,
                true,
            ),
        ] {
            let mut replies = vec![available(), None];
            if !close {
                replies.push(reply);
            }
            let mut case = Case::new(
                name,
                replies,
                if close { UPGRADE } else { REQUERY },
                code,
                &out,
                &err,
            );
            case.close_after_replies = close;
            case.archive = archive;
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn store_query_and_non_transport_upgrade_errors() {
        for (name, kind, diagnostic, snippets) in [
            (
                "旧库",
                LocalErrorKind::StoreUnavailable,
                Some(legacy()),
                vec!["/tmp/sessions.git", "/tmp/invocations.git", "legacy_stores"],
            ),
            (
                "损坏",
                LocalErrorKind::StoreUnavailable,
                Some(corruption()),
                vec!["nodes", "坏键", "corruption"],
            ),
            ("占用", LocalErrorKind::StoreUnavailable, None, vec![]),
            ("繁忙", LocalErrorKind::Busy, None, vec![]),
            ("停止", LocalErrorKind::Stopping, None, vec![]),
        ] {
            let mut error = LocalError::new(kind, "模拟查询失败");
            error.store = diagnostic.map(Box::new);
            let mut case = Case::new(
                name,
                vec![error_reply(error)],
                QUERY,
                1,
                &[],
                &["错误：无法检查会话库格式。\n详细信息：", "模拟查询失败"],
            );
            case.err.extend(snippets.into_iter().map(String::from));
            check_case(case).await;
        }
        check_case(Case::new(
            "查询断连",
            vec![None],
            QUERY,
            1,
            &[],
            &[
                "错误：无法检查会话库格式。\n详细信息：",
                "后台未回写响应即关闭了连接",
            ],
        ))
        .await;
        let mut legacy_error = LocalError::new(LocalErrorKind::StoreUnavailable, "存在旧库");
        legacy_error.store = Some(Box::new(legacy()));
        for (name, error, snippets) in [
            (
                "并发升级",
                LocalError::new(
                    LocalErrorKind::StoreUnavailable,
                    "会话库正在升级，暂不接受访问会话库的请求",
                ),
                vec![
                    "错误：无法升级会话库。\n详细信息：",
                    "会话库正在升级，暂不接受访问会话库的请求",
                ],
            ),
            (
                "后台停止",
                LocalError::new(LocalErrorKind::Stopping, "后台正在停止，拒绝升级会话库"),
                vec![
                    "错误：无法升级会话库。\n详细信息：",
                    "后台正在停止，拒绝升级会话库",
                ],
            ),
            (
                "升级线程失败",
                LocalError::recovery(RecoveryCause::WorkerFailed),
                vec![
                    "错误：无法确认会话库是否已升级。\n升级前的副本可能已保存到：/tmp/lattice.redb.v11.bak\n请检查后台状态，然后执行 `lattice daemon restart`，确认会话库是否已升级。\n详细信息：session store recovery required\n",
                ],
            ),
            (
                "升级发现旧库",
                legacy_error,
                vec![
                    "错误：无法升级会话库。\n详细信息：",
                    "legacy_stores",
                    "/tmp/sessions.git",
                    "/tmp/invocations.git",
                ],
            ),
        ] {
            check_case(Case::new(
                name,
                vec![available(), error_reply(error)],
                UPGRADE,
                1,
                &[],
                &snippets,
            ))
            .await;
        }
    }
}
