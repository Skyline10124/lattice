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

#[derive(Clone, Copy)]
pub(super) enum UpgradeCommand {
    Restart,
    Install,
}

impl UpgradeCommand {
    fn name(self) -> &'static str {
        match self {
            Self::Restart => "lattice daemon restart",
            Self::Install => "lattice daemon install",
        }
    }
}

pub(super) async fn check_and_upgrade_store(
    state_root: &Path,
    command: UpgradeCommand,
    upgrade_store: bool,
) -> ExitCode {
    let client = LocalClient::new(StateLayout::in_state_root(state_root));
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    run_store_upgrade_flow(
        &client,
        state_root,
        command,
        upgrade_store,
        interactive,
        &mut io::BufReader::new(io::stdin()),
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

// 测试注入终端状态与输入输出流，生产入口与测试共用完整流程。
#[allow(clippy::too_many_arguments)]
async fn run_store_upgrade_flow<R: BufRead, WOut: Write, WErr: Write>(
    client: &LocalClient,
    state_root: &Path,
    command: UpgradeCommand,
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
                "当前不在交互式终端中，未升级会话库，原数据保持不变；后台已照常运行，但访问会话库的请求会因格式不符被拒绝。"
            );
            write_retry_guidance(command, "升级", err);
            return ExitCode::FAILURE;
        }
        match confirm_upgrade_in_terminal(&plan, input, err) {
            Ok(true) => {}
            Ok(false) => {
                let _ = writeln!(
                    err,
                    "未升级会话库，原数据保持不变；后台已照常运行，但访问会话库的请求会因格式不符被拒绝。"
                );
                write_retry_guidance(command, "升级", err);
                return ExitCode::FAILURE;
            }
            Err(error) => {
                let _ = writeln!(
                    err,
                    "错误：读取确认输入失败（{error}），未升级会话库，原数据保持不变；后台已照常运行，但访问会话库的请求会因格式不符被拒绝。"
                );
                write_retry_guidance(command, "升级", err);
                return ExitCode::FAILURE;
            }
        }
    }
    execute_upgrade(client, &store_path, command, &plan, out, err).await
}

fn write_paths(label: &str, paths: &[PathBuf], out: &mut impl Write) {
    if paths.is_empty() {
        let _ = writeln!(out, "{label}：无");
    } else {
        let _ = writeln!(out, "{label}：");
        for path in paths {
            let _ = writeln!(out, "  {}", path.display());
        }
    }
}

fn write_upgrade_plan(plan: &StoreUpgradePlan, terminal: bool, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "检测到旧版会话库（格式版本 {}），可升级到版本 {}。",
        plan.from_version, plan.to_version
    );
    if terminal {
        let _ = writeln!(err, "升级后旧版本二进制将无法读取新格式。");
    }
    let _ = writeln!(err, "升级前将写入副本：{}", plan.backup_path.display());
    write_paths("将删除的旧副本", &plan.old_backups, err);
}

fn write_retry_guidance(command: UpgradeCommand, action: &str, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "如需{action}，请带 `--upgrade-store` 重新执行 `{}`。",
        command.name()
    );
}

fn confirm_upgrade_in_terminal(
    plan: &StoreUpgradePlan,
    input: &mut impl BufRead,
    err: &mut impl Write,
) -> io::Result<bool> {
    write_upgrade_plan(plan, true, err);
    let _ = write!(err, "是否立即升级会话库？[y/N] ");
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
    command: UpgradeCommand,
    plan: &StoreUpgradePlan,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match client.upgrade_store().await {
        Ok(result) => report_upgrade_result(store_path, &result, out, err),
        Err(error) if error.kind == LocalErrorKind::Transport => {
            requery_after_lost_receipt(client, store_path, command, plan, &error, out, err).await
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
        "未改动原数据，也未写入副本；旧会话将无法被当前版本读取。"
    );
    let _ = writeln!(
        err,
        "如需归档旧库：把 {} 改名或移走，新名字不要用 `lattice.redb.v<版本号>.bak` 的形式，这类文件会在之后的升级中被当作旧副本删除；之后第一个用到会话库的请求会新建当前格式的空库，无需重启后台。",
        store_path.display()
    );
}

fn report_hard_cut(store_path: &Path, info: &StoreHardCutInfo, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "错误：会话库格式版本 {} 升级到版本 {} 的转换链在版本 {} 存在硬切（{}），无法自动转换。",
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
                "错误：会话库格式版本 {} 低于自动转换起点版本 {min_version}，没有升级到版本 {} 的转换链，无法自动转换。",
                info.found_version, info.supported_version
            );
            write_archive_guidance(store_path, err);
        }
        StoreNoMigrationReason::NewerThanSupported => {
            let _ = writeln!(
                err,
                "错误：会话库格式版本 {} 高于当前后台支持的最高版本 {}，没有可用的转换链。",
                info.found_version, info.supported_version
            );
            let _ = writeln!(
                err,
                "未改动原数据，也未写入副本；请换用支持格式版本 {} 的新版本。",
                info.found_version
            );
        }
    }
}

fn stage_label(stage: StoreUpgradeFailureStage) -> &'static str {
    match stage {
        StoreUpgradeFailureStage::Backup => "写出副本",
        StoreUpgradeFailureStage::PrepareTransaction => "准备升级事务",
        StoreUpgradeFailureStage::Transform => "转换记录",
        StoreUpgradeFailureStage::Validate => "提交前整库校验",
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
                "已将会话库从格式版本 {} 升级到版本 {}。",
                report.from_version, report.to_version
            );
            let _ = writeln!(out, "已保留升级前副本：{}", report.backup_path.display());
            write_paths("已删除旧副本", &report.removed_old_backups, out);
            if !report.cleanup_warnings.is_empty() {
                let _ = writeln!(
                    err,
                    "警告：会话库已升级成功，但清理部分旧副本失败（不影响升级结果）："
                );
                for warning in &report.cleanup_warnings {
                    let _ = writeln!(err, "  {}：{}", warning.path.display(), warning.reason);
                }
            }
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::AlreadyCurrent { version } => {
            let _ = writeln!(out, "会话库已是当前格式（版本 {version}），无需升级。");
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
                "错误：会话库从格式版本 {from_version} 升级到版本 {to_version} 在提交前失败（版本 {failed_version}，阶段：{}）：{reason}",
                stage_label(*stage)
            );
            let _ = writeln!(err, "事务未提交，原会话库数据与既有副本均保持不变。");
            if let Some(path) = backup_path {
                let _ = writeln!(err, "已写入的升级前副本：{}", path.display());
            }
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
                "已将会话库从格式版本 {from_version} 升级到版本 {to_version}（提交返回错误后，经重新打开并整库校验确认已升级成功）。"
            );
            let _ = writeln!(
                out,
                "已保留升级前副本：{}（未自动清理更早副本）。",
                backup_path.display()
            );
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::CommitVerifiedNotUpgraded {
            from_version,
            to_version,
            backup_path,
        } => {
            let _ = writeln!(
                err,
                "错误：会话库升级未生效（提交返回错误后，经重新打开核对确认库仍保持格式版本 {from_version}，未升级到版本 {to_version}）。"
            );
            let _ = writeln!(
                err,
                "已保留升级前副本：{}（未删除任何副本）。",
                backup_path.display()
            );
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
                "错误：会话库从格式版本 {from_version} 升级到版本 {to_version} 的结果未知：{reason}"
            );
            let _ = writeln!(
                err,
                "未删除任何副本，升级前副本位于：{}",
                backup_path.display()
            );
            let _ = writeln!(err, "请排查原因并核对会话库状态。");
            write_store_diagnostic(store.as_deref(), err);
            ExitCode::FAILURE
        }
    }
}

async fn requery_after_lost_receipt(
    client: &LocalClient,
    store_path: &Path,
    command: UpgradeCommand,
    plan: &StoreUpgradePlan,
    upgrade_error: &LocalError,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match client.store_format().await {
        Ok(StoreFormatStatus::Current { version }) => {
            let _ = writeln!(
                out,
                "升级请求的回执丢失，经重新查询确认会话库已是当前格式（版本 {version}）。"
            );
            return ExitCode::SUCCESS;
        }
        Ok(StoreFormatStatus::UpgradeAvailable { plan: current }) => {
            let _ = writeln!(
                err,
                "错误：升级请求的回执丢失，经重新查询确认会话库未升级（当前仍为格式版本 {}，目标版本 {}）。",
                current.from_version, current.to_version
            );
            write_retry_guidance(command, "重试", err);
        }
        Ok(StoreFormatStatus::HardCut { info }) => {
            let _ = writeln!(
                err,
                "错误：升级请求的回执丢失，经重新查询确认会话库未升级。"
            );
            report_hard_cut(store_path, &info, err);
        }
        Ok(StoreFormatStatus::NoMigrationPath {
            info:
                info @ StoreNoMigrationPathInfo {
                    reason: StoreNoMigrationReason::BelowRetentionFloor { .. },
                    ..
                },
        }) => {
            let _ = writeln!(
                err,
                "错误：升级请求的回执丢失，经重新查询确认会话库未升级。"
            );
            report_no_migration_path(store_path, &info, err);
        }
        Ok(StoreFormatStatus::NotInitialized) => {
            report_abnormal_requery("库不存在", plan, upgrade_error, err);
        }
        Ok(StoreFormatStatus::NoMigrationPath { info }) => {
            let abnormal = format!(
                "库格式版本 {} 高于当前支持版本 {}",
                info.found_version, info.supported_version
            );
            report_abnormal_requery(&abnormal, plan, upgrade_error, err);
        }
        Err(error) => {
            let _ = writeln!(
                err,
                "错误：升级请求的回执丢失（{}），重新查询会话库格式也失败（{}），升级结果未知。",
                upgrade_error.message, error.message
            );
            let _ = writeln!(
                err,
                "如已生成升级前副本，路径为：{}",
                plan.backup_path.display()
            );
            let _ = writeln!(
                err,
                "请待后台恢复后执行 `lattice daemon status` 与 `lattice daemon restart` 核对会话库状态。"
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
        "错误：升级请求的回执丢失（{}），重新查询得到异常状态（{abnormal}），升级结果未知。",
        upgrade_error.message
    );
    let _ = writeln!(
        err,
        "如已生成升级前副本，路径为：{}",
        plan.backup_path.display()
    );
    let _ = writeln!(err, "请核对会话库状态后再决定后续操作。");
}

fn report_query_error(error: &LocalError, err: &mut impl Write) {
    let _ = writeln!(err, "错误：查询会话库格式失败：{}", error.message);
    write_store_diagnostic(error.store.as_deref(), err);
}

fn report_upgrade_error(plan: &StoreUpgradePlan, error: &LocalError, err: &mut impl Write) {
    if error.recovery.is_some() {
        let _ = writeln!(err, "错误：会话库升级结果未知（{}）。", error.message);
        let _ = writeln!(
            err,
            "如已生成升级前副本，路径为：{}",
            plan.backup_path.display()
        );
        let _ = writeln!(err, "请检查后台状态并核对会话库后再操作。");
    } else {
        let _ = writeln!(err, "错误：升级会话库失败：{}", error.message);
    }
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
        command: UpgradeCommand,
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
                absent: vec![],
                command: UpgradeCommand::Restart,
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
                case.command,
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
            if expected.is_empty() {
                assert!(text.is_empty(), "{} 的 {stream} 应为空：{text}", case.name);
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
                    "旧会话将无法被当前版本读取".into(),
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
                vec!["11", "13", "不可逆", "未改动原数据，也未写入副本"],
                true,
            ),
            (
                "低于起点",
                StoreFormatStatus::NoMigrationPath { info: below() },
                1,
                vec!["10", "11", "低于自动转换起点"],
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
                    "高于当前后台支持的最高版本",
                    "请换用支持格式版本 12 的新版本",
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
                case.absent.push("如需归档旧库");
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
        for (name, command, interactive, flag, input, old, confirmed, snippets) in [
            (
                "终端 y",
                UpgradeCommand::Restart,
                true,
                false,
                Input::Bytes(b"y\n"),
                false,
                true,
                vec!["11", "12", BACKUP, "将删除的旧副本：无", "[y/N]"],
            ),
            (
                "终端 YES",
                UpgradeCommand::Install,
                true,
                false,
                Input::Bytes(b"YES\r\n"),
                true,
                true,
                vec![OLD1, OLD2, "[y/N]"],
            ),
            (
                "回车",
                UpgradeCommand::Restart,
                true,
                false,
                Input::Bytes(b"\n"),
                false,
                false,
                vec![
                    "[y/N]",
                    "未升级会话库",
                    "--upgrade-store",
                    "lattice daemon restart",
                ],
            ),
            (
                "拒绝 n",
                UpgradeCommand::Install,
                true,
                false,
                Input::Bytes(b"n\n"),
                false,
                false,
                vec!["未升级会话库", "--upgrade-store", "lattice daemon install"],
            ),
            (
                "其他词",
                UpgradeCommand::Install,
                true,
                false,
                Input::Bytes(b"other\n"),
                false,
                false,
                vec!["未升级会话库", "--upgrade-store", "lattice daemon install"],
            ),
            (
                "非法 UTF-8",
                UpgradeCommand::Restart,
                true,
                false,
                Input::Bytes(b"\xff\n"),
                false,
                false,
                vec!["未升级会话库", "--upgrade-store"],
            ),
            (
                "EOF",
                UpgradeCommand::Restart,
                true,
                false,
                Input::Bytes(b""),
                false,
                false,
                vec!["[y/N] \n未升级会话库", "--upgrade-store"],
            ),
            (
                "读入失败",
                UpgradeCommand::Restart,
                true,
                false,
                Input::Failed,
                false,
                false,
                vec![
                    "读取确认输入失败",
                    "模拟读取失败",
                    "未升级会话库",
                    "--upgrade-store",
                ],
            ),
            (
                "非终端 restart",
                UpgradeCommand::Restart,
                false,
                false,
                Input::Bytes(b"y\n"),
                false,
                false,
                vec![
                    "11",
                    "12",
                    BACKUP,
                    "将删除的旧副本：无",
                    "当前不在交互式终端中",
                    "--upgrade-store",
                    "lattice daemon restart",
                ],
            ),
            (
                "非终端 install",
                UpgradeCommand::Install,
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
                    "当前不在交互式终端中",
                    "--upgrade-store",
                    "lattice daemon install",
                ],
            ),
            (
                "终端显式标志",
                UpgradeCommand::Restart,
                true,
                true,
                Input::Forbidden,
                false,
                true,
                vec![],
            ),
            (
                "非终端显式标志",
                UpgradeCommand::Install,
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
                    &["已将会话库从格式版本 11 升级到版本 12。", BACKUP]
                } else {
                    &[]
                },
                &snippets,
            );
            case.command = command;
            case.interactive = interactive;
            case.upgrade_store = flag;
            case.input = input;
            if !interactive || flag {
                case.absent.push("[y/N]");
            }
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
                vec!["11", "12", BACKUP, "已删除旧副本：无"],
                vec![],
                false,
            ),
            (
                "成功有旧副本",
                StoreUpgradeResult::Upgraded { report: removed },
                0,
                vec!["11", "12", BACKUP, OLD1],
                vec![],
                false,
            ),
            (
                "清理告警",
                StoreUpgradeResult::Upgraded { report: warned },
                0,
                vec!["11", "12", BACKUP],
                vec!["警告：", OLD1, "权限不足"],
                false,
            ),
            (
                "已是当前格式",
                StoreUpgradeResult::AlreadyCurrent { version: 12 },
                0,
                vec!["已是当前格式", "12"],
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
                vec!["低于自动转换起点"],
                true,
            ),
            (
                "期间高于支持版本",
                StoreUpgradeResult::NoMigrationPath {
                    info: newer(13, 12),
                },
                1,
                vec![],
                vec!["换用支持格式版本 13 的新版本"],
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
                vec!["11", "12", "重新打开", BACKUP],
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
                vec!["升级未生效", "11", "12", BACKUP],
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
                    "结果未知",
                    "核对失败",
                    BACKUP,
                    "\"type\":\"corruption\"",
                    "坏键",
                ],
                false,
            ),
        ];
        for (stage, label, backup, store) in [
            (StoreUpgradeFailureStage::Backup, "写出副本", None, None),
            (
                StoreUpgradeFailureStage::PrepareTransaction,
                "准备升级事务",
                Some(PathBuf::from(BACKUP)),
                None,
            ),
            (
                StoreUpgradeFailureStage::Transform,
                "转换记录",
                Some(BACKUP.into()),
                None,
            ),
            (
                StoreUpgradeFailureStage::Validate,
                "提交前整库校验",
                Some(BACKUP.into()),
                Some(Box::new(corruption())),
            ),
        ] {
            let mut snippets = vec!["11", "12", "版本 12", label, "模拟提交前失败"];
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
            case.absent.push("lattice daemon restart");
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn upgrade_receipt_loss_requery_matrix() {
        for (name, reply, code, out, err, archive, close) in [
            (
                "重查当前格式",
                format_reply(StoreFormatStatus::Current { version: 12 }),
                0,
                vec!["升级请求的回执丢失，经重新查询确认会话库已是当前格式（版本 12）。"],
                vec![],
                false,
                false,
            ),
            (
                "重查可升级",
                available(),
                1,
                vec![],
                vec!["回执丢失", "未升级", "11", "12", "--upgrade-store"],
                false,
                false,
            ),
            (
                "重查硬切",
                format_reply(StoreFormatStatus::HardCut { info: hard_cut() }),
                1,
                vec![],
                vec!["回执丢失", "未升级", "硬切"],
                true,
                false,
            ),
            (
                "重查低于起点",
                format_reply(StoreFormatStatus::NoMigrationPath { info: below() }),
                1,
                vec![],
                vec!["回执丢失", "未升级"],
                true,
                false,
            ),
            (
                "重查未初始化",
                format_reply(StoreFormatStatus::NotInitialized),
                1,
                vec![],
                vec!["结果未知", "库不存在", BACKUP],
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
                vec!["结果未知", "13", BACKUP],
                false,
                false,
            ),
            (
                "重查恢复错误",
                error_reply(LocalError::recovery(RecoveryCause::WorkerFailed)),
                1,
                vec![],
                vec!["结果未知", "session store recovery required", BACKUP],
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
                vec!["结果未知", "模拟重查传输失败", BACKUP],
                false,
                false,
            ),
            (
                "后台停止",
                None,
                1,
                vec![],
                vec!["结果未知", BACKUP],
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
                &["查询会话库格式失败", "模拟查询失败"],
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
            &["查询会话库格式失败", "后台未回写响应即关闭了连接"],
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
                vec!["升级会话库失败", "会话库正在升级，暂不接受访问会话库的请求"],
            ),
            (
                "后台停止",
                LocalError::new(LocalErrorKind::Stopping, "后台正在停止，拒绝升级会话库"),
                vec!["升级会话库失败", "后台正在停止，拒绝升级会话库"],
            ),
            (
                "升级线程失败",
                LocalError::recovery(RecoveryCause::WorkerFailed),
                vec!["升级结果未知", BACKUP],
            ),
            (
                "升级发现旧库",
                legacy_error,
                vec![
                    "升级会话库失败",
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
