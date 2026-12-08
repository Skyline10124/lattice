// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 重启、安装与 IM 重载共用的会话库及 IM 台账格式查询、确认、升级与结果报告。

use lattice_local::{
    ImMountResult, LocalClient, LocalError, LocalErrorKind, StateLayout, StoreDiagnostic,
    StoreFormatStatus, StoreHardCutInfo, StoreNoMigrationPathInfo, StoreNoMigrationReason,
    StoreUpgradeFailureStage, StoreUpgradePlan, StoreUpgradeResult,
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpgradeTarget {
    SessionStore,
    ImLedger {
        retry_flag: &'static str,
        check_cmd: &'static str,
    },
}

impl UpgradeTarget {
    const fn daemon_im_ledger() -> Self {
        Self::ImLedger {
            retry_flag: "--upgrade-store",
            check_cmd: "lattice daemon restart",
        }
    }

    const fn reload_im_ledger() -> Self {
        Self::ImLedger {
            retry_flag: "--upgrade-ledger",
            check_cmd: "lattice im reload --upgrade-ledger",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::SessionStore => "会话库",
            Self::ImLedger { .. } => "IM 台账",
        }
    }

    const fn after_zh(self) -> &'static str {
        match self {
            Self::SessionStore => "会话库",
            Self::ImLedger { .. } => " IM 台账",
        }
    }

    const fn cannot_use_clause(self) -> &'static str {
        match self {
            Self::SessionStore => "会话库未升级，升级前无法使用会话",
            Self::ImLedger { .. } => "IM 台账未升级，升级前无法使用 IM",
        }
    }

    const fn existing_data_noun(self) -> &'static str {
        match self {
            Self::SessionStore => "已有会话",
            Self::ImLedger { .. } => "已有 IM 台账",
        }
    }

    const fn next_create_line(self) -> &'static str {
        match self {
            Self::SessionStore => "下次新建会话时，LATTICE 会自动创建新的会话库",
            Self::ImLedger { .. } => "下次记录 IM 消息时，LATTICE 会自动创建新的 IM 台账",
        }
    }

    const fn retry_flag(self) -> &'static str {
        match self {
            Self::SessionStore => "--upgrade-store",
            Self::ImLedger { retry_flag, .. } => retry_flag,
        }
    }

    const fn check_cmd(self) -> &'static str {
        match self {
            Self::SessionStore => "lattice daemon restart",
            Self::ImLedger { check_cmd, .. } => check_cmd,
        }
    }

    const fn transform_stage_label(self) -> &'static str {
        match self {
            Self::SessionStore => "转换会话数据",
            Self::ImLedger { .. } => "转换台账数据",
        }
    }

    const fn not_found_abnormal(self) -> &'static str {
        match self {
            Self::SessionStore => "找不到会话库",
            Self::ImLedger { .. } => "找不到 IM 台账",
        }
    }

    fn data_path(self, state_root: &Path) -> PathBuf {
        let layout = StateLayout::in_state_root(state_root);
        let root = layout.lattice_root();
        match self {
            Self::SessionStore => root.join("lattice.redb"),
            Self::ImLedger { .. } => root.join("im").join("ledger"),
        }
    }
}

pub(super) async fn check_and_upgrade_store(state_root: &Path, upgrade_store: bool) -> ExitCode {
    let client = LocalClient::new(StateLayout::in_state_root(state_root));
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    run_daemon_upgrade_flows(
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

/// 在 `lattice daemon restart` / `lattice daemon install` 中按独立顺序检查并升级会话库与 IM 台账；
/// 任一存储受阻或失败不阻断另一存储的检查、确认与升级，最终仅在两者均成功时返回 `0`。
async fn run_daemon_upgrade_flows<R: BufRead, WOut: Write, WErr: Write>(
    client: &LocalClient,
    state_root: &Path,
    upgrade_store: bool,
    interactive: bool,
    input: &mut R,
    out: &mut WOut,
    err: &mut WErr,
) -> ExitCode {
    let store_code = run_target_upgrade_flow(
        UpgradeTarget::SessionStore,
        client,
        state_root,
        upgrade_store,
        interactive,
        input,
        out,
        err,
    )
    .await
    .map(|_| ExitCode::SUCCESS)
    .unwrap_or_else(|code| code);

    let im_code = run_target_upgrade_flow(
        UpgradeTarget::daemon_im_ledger(),
        client,
        state_root,
        upgrade_store,
        interactive,
        input,
        out,
        err,
    )
    .await
    .map(|_| ExitCode::SUCCESS)
    .unwrap_or_else(|code| code);

    if store_code == ExitCode::SUCCESS && im_code == ExitCode::SUCCESS {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// 供 `lattice im reload --upgrade-ledger` 调用的非交互 IM 台账升级入口。
///
/// 返回 `Ok(Some(mount))` 表示后台已在升级成功时顺带完成重挂；
/// 返回 `Ok(None)` 表示无需升级或重查确认已升级，需要调用方继续执行 `im_reload`；
/// 返回 `Err(ExitCode::FAILURE)` 表示已向 `stderr` 输出诊断并应直接失败退出。
pub(crate) async fn upgrade_im_ledger_for_reload(
    client: &LocalClient,
    state_root: &Path,
) -> Result<Option<ImMountResult>, ExitCode> {
    let mut empty = io::empty();
    run_im_ledger_reload_upgrade(
        client,
        state_root,
        &mut empty,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

async fn run_im_ledger_reload_upgrade<R: BufRead, WOut: Write, WErr: Write>(
    client: &LocalClient,
    state_root: &Path,
    input: &mut R,
    out: &mut WOut,
    err: &mut WErr,
) -> Result<Option<ImMountResult>, ExitCode> {
    run_target_upgrade_flow(
        UpgradeTarget::reload_im_ledger(),
        client,
        state_root,
        true,
        false,
        input,
        out,
        err,
    )
    .await
}

// 供既有单存储单元测试直接复用会话库升级流程。
#[cfg(test)]
async fn run_store_upgrade_flow<R: BufRead, WOut: Write, WErr: Write>(
    client: &LocalClient,
    state_root: &Path,
    upgrade_store: bool,
    interactive: bool,
    input: &mut R,
    out: &mut WOut,
    err: &mut WErr,
) -> ExitCode {
    run_target_upgrade_flow(
        UpgradeTarget::SessionStore,
        client,
        state_root,
        upgrade_store,
        interactive,
        input,
        out,
        err,
    )
    .await
    .map(|_| ExitCode::SUCCESS)
    .unwrap_or_else(|code| code)
}

#[allow(clippy::too_many_arguments)]
async fn run_target_upgrade_flow<R: BufRead, WOut: Write, WErr: Write>(
    target: UpgradeTarget,
    client: &LocalClient,
    state_root: &Path,
    skip_confirm: bool,
    interactive: bool,
    input: &mut R,
    out: &mut WOut,
    err: &mut WErr,
) -> Result<Option<ImMountResult>, ExitCode> {
    let status = match query_format(target, client).await {
        Ok(status) => status,
        Err(error) => {
            report_query_error(target, &error, err);
            return Err(ExitCode::FAILURE);
        }
    };
    let data_path = target.data_path(state_root);
    let plan = match status {
        StoreFormatStatus::NotInitialized | StoreFormatStatus::Current { .. } => {
            return Ok(None);
        }
        StoreFormatStatus::HardCut { info } => {
            report_hard_cut(target, &data_path, &info, err);
            return Err(ExitCode::FAILURE);
        }
        StoreFormatStatus::NoMigrationPath { info } => {
            report_no_migration_path(target, &data_path, &info, err);
            return Err(ExitCode::FAILURE);
        }
        StoreFormatStatus::BackupExists { plan } => {
            let _ = writeln!(err, "错误：已存在同名文件，无法保存升级前的副本");
            let _ = writeln!(err, "{}", target.cannot_use_clause());
            let _ = writeln!(
                err,
                "若要升级，请将 {} 移到其他目录，然后加上 `{}` 重新执行命令",
                plan.backup_path.display(),
                target.retry_flag()
            );
            return Err(ExitCode::FAILURE);
        }
        StoreFormatStatus::UpgradeAvailable { plan } => plan,
    };
    if !skip_confirm {
        if !interactive {
            write_upgrade_plan(target, &plan, false, err);
            let _ = writeln!(err, "命令不在终端中运行，{}", target.cannot_use_clause());
            write_retry_guidance(target, "升级", err);
            return Err(ExitCode::FAILURE);
        }
        match confirm_upgrade_in_terminal(target, &plan, input, err) {
            Ok(true) => {}
            Ok(false) => {
                let _ = writeln!(err, "{}", target.cannot_use_clause());
                write_retry_guidance(target, "升级", err);
                return Err(ExitCode::FAILURE);
            }
            Err(error) => {
                let _ = writeln!(err, "错误：无法读取回答，{}", target.cannot_use_clause());
                write_retry_guidance(target, "升级", err);
                let _ = writeln!(err, "详细信息：{error}");
                return Err(ExitCode::FAILURE);
            }
        }
    }
    execute_upgrade(target, client, &data_path, &plan, out, err).await
}

async fn query_format(
    target: UpgradeTarget,
    client: &LocalClient,
) -> lattice_local::Result<StoreFormatStatus> {
    match target {
        UpgradeTarget::SessionStore => client.store_format().await,
        UpgradeTarget::ImLedger { .. } => client.im_ledger_format().await,
    }
}

fn write_paths(label: &str, paths: &[PathBuf], out: &mut impl Write) {
    if !paths.is_empty() {
        let _ = writeln!(out, "{label}：");
        for path in paths {
            let _ = writeln!(out, "  {}", path.display());
        }
    }
}

fn write_upgrade_plan(
    target: UpgradeTarget,
    plan: &StoreUpgradePlan,
    terminal: bool,
    err: &mut impl Write,
) {
    let name = target.name();
    let _ = writeln!(
        err,
        "{name}需要从版本 {} 升级到版本 {}",
        plan.from_version, plan.to_version
    );
    if terminal {
        let _ = writeln!(
            err,
            "升级后，旧版本的 LATTICE 将无法读取{}",
            target.after_zh()
        );
    }
    let _ = writeln!(err, "升级前的副本将保存到：{}", plan.backup_path.display());
    write_paths("升级成功后将删除以下旧副本", &plan.old_backups, err);
}

fn write_retry_guidance(target: UpgradeTarget, action: &str, err: &mut impl Write) {
    let _ = writeln!(
        err,
        "若要{action}，请加上 `{}` 重新执行命令",
        target.retry_flag()
    );
}

fn confirm_upgrade_in_terminal(
    target: UpgradeTarget,
    plan: &StoreUpgradePlan,
    input: &mut impl BufRead,
    err: &mut impl Write,
) -> io::Result<bool> {
    write_upgrade_plan(target, plan, true, err);
    let _ = write!(err, "要现在升级{}吗？[y/N] ", target.after_zh());
    let _ = err.flush();

    // 最长合法肯定回答为 `"yes\r\n"`（5 字节）；用 6 字节栈缓冲捕获前缀并始终消费到行尾 `\n` 或 EOF，
    // 既保持常数内存，又避免超长单行的尾部残留到下一项存储的确认提问中。
    let mut head = [0_u8; 6];
    let mut head_len = 0;
    let mut saw_newline = false;
    loop {
        match input.fill_buf() {
            Ok([]) => break,
            Ok(chunk) => {
                if let Some(newline_pos) = chunk.iter().position(|&b| b == b'\n') {
                    let take_end = newline_pos + 1;
                    let copy_len = (head.len() - head_len).min(take_end);
                    head[head_len..head_len + copy_len].copy_from_slice(&chunk[..copy_len]);
                    head_len += copy_len;
                    input.consume(take_end);
                    saw_newline = true;
                    break;
                }
                let copy_len = (head.len() - head_len).min(chunk.len());
                head[head_len..head_len + copy_len].copy_from_slice(&chunk[..copy_len]);
                head_len += copy_len;
                let len = chunk.len();
                input.consume(len);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = writeln!(err);
                return Err(error);
            }
        }
    }
    if !saw_newline {
        let _ = writeln!(err);
    }
    if head_len == 0 || head_len == head.len() {
        return Ok(false);
    }
    Ok(std::str::from_utf8(&head[..head_len]).is_ok_and(parse_upgrade_confirmation))
}

fn parse_upgrade_confirmation(raw: &str) -> bool {
    ["y", "yes", "y\n", "yes\n", "y\r\n", "yes\r\n"]
        .iter()
        .any(|answer| raw.eq_ignore_ascii_case(answer))
}

async fn execute_upgrade(
    target: UpgradeTarget,
    client: &LocalClient,
    data_path: &Path,
    plan: &StoreUpgradePlan,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<ImMountResult>, ExitCode> {
    let outcome = match target {
        UpgradeTarget::SessionStore => client.upgrade_store().await.map(|result| (result, None)),
        UpgradeTarget::ImLedger { .. } => client
            .upgrade_im_ledger()
            .await
            .map(|reply| (reply.result, reply.mount)),
    };
    match outcome {
        Ok((result, mount)) => {
            if report_upgrade_result(target, data_path, &result, out, err) == ExitCode::SUCCESS {
                Ok(mount)
            } else {
                Err(ExitCode::FAILURE)
            }
        }
        Err(error) if error.kind == LocalErrorKind::Transport => {
            requery_after_lost_receipt(target, client, data_path, plan, &error, out, err).await
        }
        Err(error) => {
            report_upgrade_error(target, plan, &error, err);
            Err(ExitCode::FAILURE)
        }
    }
}

fn write_archive_guidance(target: UpgradeTarget, data_path: &Path, err: &mut impl Write) {
    let name = target.name();
    let _ = writeln!(
        err,
        "{name}保持原样，但当前版本的 LATTICE 无法读取{}",
        target.existing_data_noun()
    );
    let _ = writeln!(
        err,
        "若要开始使用新的{}，请将 {} 重命名或移到其他位置",
        target.after_zh(),
        data_path.display()
    );
    let _ = writeln!(
        err,
        "新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除"
    );
    let _ = writeln!(err, "{}", target.next_create_line());
}

fn report_hard_cut(
    target: UpgradeTarget,
    data_path: &Path,
    info: &StoreHardCutInfo,
    err: &mut impl Write,
) {
    let _ = writeln!(err, "错误：无法升级{}：{}", target.after_zh(), info.reason);
    write_archive_guidance(target, data_path, err);
}

fn report_no_migration_path(
    target: UpgradeTarget,
    data_path: &Path,
    info: &StoreNoMigrationPathInfo,
    err: &mut impl Write,
) {
    let name = target.name();
    match info.reason {
        StoreNoMigrationReason::BelowRetentionFloor { .. } => {
            let _ = writeln!(err, "错误：{name}格式过旧，无法升级");
            write_archive_guidance(target, data_path, err);
        }
        StoreNoMigrationReason::NewerThanSupported => {
            let _ = writeln!(err, "错误：{name}来自较新版本的 LATTICE，无法使用");
            let _ = writeln!(err, "请安装最新版本的 LATTICE");
        }
    }
}

fn stage_label(target: UpgradeTarget, stage: StoreUpgradeFailureStage) -> &'static str {
    match stage {
        StoreUpgradeFailureStage::Backup => "保存副本",
        StoreUpgradeFailureStage::PrepareTransaction => "准备升级",
        StoreUpgradeFailureStage::Transform => target.transform_stage_label(),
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
    target: UpgradeTarget,
    data_path: &Path,
    result: &StoreUpgradeResult,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let name = target.name();
    match result {
        StoreUpgradeResult::Upgraded { report } => {
            let _ = writeln!(
                out,
                "{name}已从版本 {} 升级到版本 {}",
                report.from_version, report.to_version
            );
            let _ = writeln!(
                out,
                "升级前的副本已保存到：{}",
                report.backup_path.display()
            );
            write_paths("已删除以下旧副本", &report.removed_old_backups, out);
            if !report.cleanup_warnings.is_empty() {
                let _ = writeln!(err, "警告：以下旧副本未能删除：");
                for warning in &report.cleanup_warnings {
                    let _ = writeln!(err, "  {}：{}", warning.path.display(), warning.reason);
                }
            }
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::AlreadyCurrent { .. } => {
            let _ = writeln!(out, "{name}已是最新格式");
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::HardCut { info } => {
            report_hard_cut(target, data_path, info, err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::NoMigrationPath { info } => {
            report_no_migration_path(target, data_path, info, err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::BeforeCommitFailed {
            failed_version,
            stage,
            backup_path,
            reason,
            store,
            ..
        } => {
            let _ = writeln!(err, "错误：升级失败，{name}和已有的副本保持原样");
            if let Some(path) = backup_path {
                let _ = writeln!(err, "升级前的副本已保存到：{}", path.display());
            }
            let _ = writeln!(
                err,
                "详细信息：{}出错（版本 {failed_version}）：{reason}",
                stage_label(target, *stage)
            );
            write_store_diagnostic(store.as_deref(), err);
            ExitCode::FAILURE
        }
        StoreUpgradeResult::CommitVerifiedUpgraded {
            from_version,
            to_version,
            backup_path,
        } => {
            let _ = writeln!(out, "{name}已从版本 {from_version} 升级到版本 {to_version}");
            let _ = writeln!(out, "升级前的副本已保存到：{}", backup_path.display());
            ExitCode::SUCCESS
        }
        StoreUpgradeResult::CommitVerifiedNotUpgraded { backup_path, .. } => {
            let _ = writeln!(err, "错误：升级失败，{name}和已有的副本保持原样");
            let _ = writeln!(err, "升级前的副本已保存到：{}", backup_path.display());
            let _ = writeln!(
                err,
                "若要重试，请将升级前的副本移到其他目录，然后加上 `{}` 重新执行命令",
                target.retry_flag()
            );
            ExitCode::FAILURE
        }
        StoreUpgradeResult::CommitOutcomeUnknown {
            backup_path,
            reason,
            store,
            ..
        } => {
            let after_zh = target.after_zh();
            let _ = writeln!(err, "错误：无法确认{after_zh}是否已升级，所有副本都已保留");
            let _ = writeln!(err, "升级前的副本已保存到：{}", backup_path.display());
            let _ = writeln!(err, "请执行 `{}` 检查{after_zh}", target.check_cmd());
            let _ = writeln!(err, "详细信息：{reason}");
            write_store_diagnostic(store.as_deref(), err);
            ExitCode::FAILURE
        }
    }
}

async fn requery_after_lost_receipt(
    target: UpgradeTarget,
    client: &LocalClient,
    data_path: &Path,
    plan: &StoreUpgradePlan,
    upgrade_error: &LocalError,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<Option<ImMountResult>, ExitCode> {
    let name = target.name();
    match query_format(target, client).await {
        Ok(StoreFormatStatus::Current { version }) => {
            let _ = writeln!(
                out,
                "{name}已从版本 {} 升级到版本 {version}",
                plan.from_version
            );
            let _ = writeln!(out, "升级前的副本已保存到：{}", plan.backup_path.display());
            if target == UpgradeTarget::daemon_im_ledger() {
                let _ = client.im_reload().await;
            }
            return Ok(None);
        }
        Ok(StoreFormatStatus::UpgradeAvailable { .. }) => {
            let _ = writeln!(err, "错误：与后台的连接已中断，{name}未升级");
            write_retry_guidance(target, "重试", err);
        }
        Ok(StoreFormatStatus::BackupExists { plan: requeried }) => {
            let _ = writeln!(err, "错误：与后台的连接已中断，{name}未升级");
            let _ = writeln!(
                err,
                "若要重试，请将 {} 移到其他目录，然后加上 `{}` 重新执行命令",
                requeried.backup_path.display(),
                target.retry_flag()
            );
        }
        Ok(StoreFormatStatus::HardCut { info }) => {
            report_hard_cut(target, data_path, &info, err);
        }
        Ok(StoreFormatStatus::NoMigrationPath {
            info:
                info @ StoreNoMigrationPathInfo {
                    reason: StoreNoMigrationReason::BelowRetentionFloor { .. },
                    ..
                },
        }) => {
            report_no_migration_path(target, data_path, &info, err);
        }
        Ok(StoreFormatStatus::NotInitialized) => {
            report_abnormal_requery(
                target,
                target.not_found_abnormal(),
                plan,
                upgrade_error,
                err,
            );
        }
        Ok(StoreFormatStatus::NoMigrationPath { .. }) => {
            report_abnormal_requery(
                target,
                &format!("{name}来自较新版本的 LATTICE"),
                plan,
                upgrade_error,
                err,
            );
        }
        Err(error) => {
            let after_zh = target.after_zh();
            let _ = writeln!(
                err,
                "错误：与后台的连接已中断，无法确认{after_zh}是否已升级"
            );
            let _ = writeln!(
                err,
                "升级前的副本可能已保存到：{}",
                plan.backup_path.display()
            );
            let _ = writeln!(err, "请执行 `{}` 检查{after_zh}", target.check_cmd());
            let _ = writeln!(
                err,
                "详细信息：{}；{}",
                upgrade_error.message, error.message
            );
            write_store_diagnostic(error.store.as_deref(), err);
        }
    }
    Err(ExitCode::FAILURE)
}

fn report_abnormal_requery(
    target: UpgradeTarget,
    abnormal: &str,
    plan: &StoreUpgradePlan,
    upgrade_error: &LocalError,
    err: &mut impl Write,
) {
    let after_zh = target.after_zh();
    let _ = writeln!(
        err,
        "错误：与后台的连接已中断，无法确认{after_zh}是否已升级"
    );
    let _ = writeln!(
        err,
        "升级前的副本可能已保存到：{}",
        plan.backup_path.display()
    );
    let _ = writeln!(err, "请执行 `{}` 检查{after_zh}", target.check_cmd());
    let _ = writeln!(err, "详细信息：{abnormal}；{}", upgrade_error.message);
}

fn report_query_error(target: UpgradeTarget, error: &LocalError, err: &mut impl Write) {
    let _ = writeln!(err, "错误：无法检查{}格式", target.after_zh());
    let _ = writeln!(err, "详细信息：{}", error.message);
    write_store_diagnostic(error.store.as_deref(), err);
}

fn report_upgrade_error(
    target: UpgradeTarget,
    plan: &StoreUpgradePlan,
    error: &LocalError,
    err: &mut impl Write,
) {
    let after_zh = target.after_zh();
    if error.recovery.is_some() {
        let _ = writeln!(err, "错误：无法确认{after_zh}是否已升级");
        let _ = writeln!(
            err,
            "升级前的副本可能已保存到：{}",
            plan.backup_path.display()
        );
        let _ = writeln!(err, "请执行 `{}` 检查{after_zh}", target.check_cmd());
    } else {
        let _ = writeln!(err, "错误：无法升级{after_zh}");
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
            let mut expected = expected.concat();
            if case.archive && stream == "stderr" {
                expected.push_str(&format!(
                    "会话库保持原样，但当前版本的 LATTICE 无法读取已有会话\n若要开始使用新的会话库，请将 {} 重命名或移到其他位置\n新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除\n下次新建会话时，LATTICE 会自动创建新的会话库\n",
                    layout.lattice_root().join("lattice.redb").display()
                ));
            }
            assert_eq!(text, expected, "{} 的 {stream} 完整输出不符", case.name);
            for snippet in &case.absent {
                assert!(
                    !text.contains(snippet),
                    "{} 的 {stream} 不应含 {snippet:?}：{text}",
                    case.name
                );
            }
        }
    }

    #[tokio::test]
    async fn store_format_non_upgrade_statuses() {
        for (name, status, code, expected, archive) in [
            ("未初始化", StoreFormatStatus::NotInitialized, 0, "", false),
            (
                "当前格式",
                StoreFormatStatus::Current { version: 11 },
                0,
                "",
                false,
            ),
            (
                "硬切",
                StoreFormatStatus::HardCut { info: hard_cut() },
                1,
                "错误：无法升级会话库：不可逆硬切\n",
                true,
            ),
            (
                "低于起点",
                StoreFormatStatus::NoMigrationPath { info: below() },
                1,
                "错误：会话库格式过旧，无法升级\n",
                true,
            ),
            (
                "高于支持版本",
                StoreFormatStatus::NoMigrationPath {
                    info: newer(12, 11),
                },
                1,
                "错误：会话库来自较新版本的 LATTICE，无法使用\n请安装最新版本的 LATTICE\n",
                false,
            ),
        ] {
            let mut case = Case::new(
                name,
                vec![format_reply(status)],
                QUERY,
                code,
                &[],
                &[expected],
            );
            case.archive = archive;
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn backup_exists_refuses_without_prompt_or_upgrade() {
        for (interactive, upgrade_store) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let mut plan = plan();
            plan.old_backups = vec![OLD1.into(), OLD2.into()];
            let mut case = Case::new(
                "已有同名文件",
                vec![format_reply(StoreFormatStatus::BackupExists { plan })],
                QUERY,
                1,
                &[],
                &[
                    "错误：已存在同名文件，无法保存升级前的副本\n",
                    "会话库未升级，升级前无法使用会话\n",
                    "若要升级，请将 /tmp/lattice.redb.v11.bak 移到其他目录，然后加上 `--upgrade-store` 重新执行命令\n",
                ],
            );
            case.interactive = interactive;
            case.upgrade_store = upgrade_store;
            case.input = Input::Forbidden;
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
            !confirm_upgrade_in_terminal(
                UpgradeTarget::SessionStore,
                &plan(),
                &mut input,
                &mut err
            )
            .unwrap(),
            "被截断的肯定前缀不得视为用户确认"
        );
        assert!(input.is_empty(), "应已将整行消费至换行符之后");
    }

    #[test]
    fn terminal_confirmation_handles_chunked_reads_and_midline_eintr() {
        // 极小 2 字节缓冲分块读取最长合法肯定回答 "YES\r\n"（5 字节）
        let mut chunked = io::BufReader::with_capacity(2, &b"YES\r\nn\n"[..]);
        let mut err = Vec::new();
        assert!(
            confirm_upgrade_in_terminal(
                UpgradeTarget::SessionStore,
                &plan(),
                &mut chunked,
                &mut err
            )
            .unwrap()
        );
        assert!(
            !confirm_upgrade_in_terminal(
                UpgradeTarget::daemon_im_ledger(),
                &im_plan(),
                &mut chunked,
                &mut err
            )
            .unwrap()
        );
        assert!(chunked.fill_buf().unwrap().is_empty());

        // 读行中途遇到 EINTR 应继续读取完整行
        struct EintrOnce<'a> {
            interrupted: bool,
            rest: &'a [u8],
        }
        impl Read for EintrOnce<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let n = self.rest.len().min(buf.len());
                buf[..n].copy_from_slice(&self.rest[..n]);
                self.rest = &self.rest[n..];
                Ok(n)
            }
        }
        let mut reader = io::BufReader::new(EintrOnce {
            interrupted: false,
            rest: b"y\n",
        });
        let mut err = Vec::new();
        assert!(
            confirm_upgrade_in_terminal(
                UpgradeTarget::SessionStore,
                &plan(),
                &mut reader,
                &mut err
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn upgrade_available_confirmation_matrix() {
        for (name, interactive, flag, input, old, confirmed) in [
            ("终端 y", true, false, Input::Bytes(b"y\n"), false, true),
            (
                "终端 YES",
                true,
                false,
                Input::Bytes(b"YES\r\n"),
                true,
                true,
            ),
            ("回车", true, false, Input::Bytes(b"\n"), false, false),
            ("拒绝 n", true, false, Input::Bytes(b"n\n"), false, false),
            (
                "其他词",
                true,
                false,
                Input::Bytes(b"other\n"),
                false,
                false,
            ),
            (
                "非法 UTF-8",
                true,
                false,
                Input::Bytes(b"\xff\n"),
                false,
                false,
            ),
            ("EOF", true, false, Input::Bytes(b""), false, false),
            ("读入失败", true, false, Input::Failed, false, false),
            (
                "非终端 restart",
                false,
                false,
                Input::Bytes(b"y\n"),
                false,
                false,
            ),
            (
                "非终端 install",
                false,
                false,
                Input::Bytes(b"y\n"),
                true,
                false,
            ),
            ("终端显式标志", true, true, Input::Forbidden, false, true),
            ("非终端显式标志", false, true, Input::Forbidden, false, true),
        ] {
            let mut plan = plan();
            if old {
                plan.old_backups = vec![OLD1.into(), OLD2.into()];
            }
            let mut replies = vec![format_reply(StoreFormatStatus::UpgradeAvailable { plan })];
            let mut out = String::new();
            if confirmed {
                replies.push(upgrade_reply(StoreUpgradeResult::Upgraded {
                    report: upgraded(),
                }));
                out = format!("会话库已从版本 11 升级到版本 12\n升级前的副本已保存到：{BACKUP}\n");
            }
            let mut err = String::new();
            if !flag {
                err.push_str("会话库需要从版本 11 升级到版本 12\n");
                if interactive {
                    err.push_str("升级后，旧版本的 LATTICE 将无法读取会话库\n");
                }
                err.push_str(&format!("升级前的副本将保存到：{BACKUP}\n"));
                if old {
                    err.push_str(&format!(
                        "升级成功后将删除以下旧副本：\n  {OLD1}\n  {OLD2}\n"
                    ));
                }
                if interactive {
                    err.push_str("要现在升级会话库吗？[y/N] ");
                    if matches!(input, Input::Bytes(b"") | Input::Failed) {
                        err.push('\n');
                    }
                }
                if !confirmed {
                    err.push_str(if !interactive {
                        "命令不在终端中运行，会话库未升级，升级前无法使用会话\n"
                    } else if matches!(input, Input::Failed) {
                        "错误：无法读取回答，会话库未升级，升级前无法使用会话\n"
                    } else {
                        "会话库未升级，升级前无法使用会话\n"
                    });
                    err.push_str("若要升级，请加上 `--upgrade-store` 重新执行命令\n");
                    if matches!(input, Input::Failed) {
                        err.push_str("详细信息：模拟读取失败\n");
                    }
                }
            }
            let mut case = Case::new(
                name,
                replies,
                if confirmed { UPGRADE } else { QUERY },
                if confirmed { 0 } else { 1 },
                &[&out],
                &[&err],
            );
            case.interactive = interactive;
            case.upgrade_store = flag;
            case.input = input;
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
        let success = format!("会话库已从版本 11 升级到版本 12\n升级前的副本已保存到：{BACKUP}\n");
        let diagnostic = serde_json::to_string(&corruption()).unwrap();
        let mut rows = vec![
            (
                "成功无旧副本",
                StoreUpgradeResult::Upgraded { report: upgraded() },
                0,
                success.clone(),
                String::new(),
                false,
            ),
            (
                "成功有旧副本",
                StoreUpgradeResult::Upgraded { report: removed },
                0,
                format!("{success}已删除以下旧副本：\n  {OLD1}\n"),
                String::new(),
                false,
            ),
            (
                "清理告警",
                StoreUpgradeResult::Upgraded { report: warned },
                0,
                success.clone(),
                format!("警告：以下旧副本未能删除：\n  {OLD1}：权限不足\n"),
                false,
            ),
            (
                "已是当前格式",
                StoreUpgradeResult::AlreadyCurrent { version: 12 },
                0,
                "会话库已是最新格式\n".into(),
                String::new(),
                false,
            ),
            (
                "期间变为硬切",
                StoreUpgradeResult::HardCut { info: hard_cut() },
                1,
                String::new(),
                "错误：无法升级会话库：不可逆硬切\n".into(),
                true,
            ),
            (
                "期间低于起点",
                StoreUpgradeResult::NoMigrationPath { info: below() },
                1,
                String::new(),
                "错误：会话库格式过旧，无法升级\n".into(),
                true,
            ),
            (
                "期间高于支持版本",
                StoreUpgradeResult::NoMigrationPath {
                    info: newer(13, 12),
                },
                1,
                String::new(),
                "错误：会话库来自较新版本的 LATTICE，无法使用\n请安装最新版本的 LATTICE\n".into(),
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
                success,
                String::new(),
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
                String::new(),
                format!(
                    "错误：升级失败，会话库和已有的副本保持原样\n升级前的副本已保存到：{BACKUP}\n若要重试，请将升级前的副本移到其他目录，然后加上 `--upgrade-store` 重新执行命令\n"
                ),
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
                String::new(),
                format!(
                    "错误：无法确认会话库是否已升级，所有副本都已保留\n升级前的副本已保存到：{BACKUP}\n请执行 `lattice daemon restart` 检查会话库\n详细信息：核对失败\n{diagnostic}\n"
                ),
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
            let mut err = "错误：升级失败，会话库和已有的副本保持原样\n".to_owned();
            if backup.is_some() {
                err.push_str(&format!("升级前的副本已保存到：{BACKUP}\n"));
            }
            err.push_str(&format!(
                "详细信息：{label}出错（版本 12）：模拟提交前失败\n"
            ));
            if store.is_some() {
                err.push_str(&format!("{diagnostic}\n"));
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
                String::new(),
                err,
                false,
            ));
        }
        for (name, result, code, out, err, archive) in rows {
            let mut case = Case::new(
                name,
                vec![available(), upgrade_reply(result)],
                UPGRADE,
                code,
                &[&out],
                &[&err],
            );
            case.archive = archive;
            check_case(case).await;
        }
    }

    const LOST_RECEIPT: &str = "后台未回写响应即关闭了连接；若仍有较旧版本的后台在运行，请执行 `systemctl --user stop lattice` 后执行 `lattice daemon start`；未受服务托管的遗留后台需先手动结束";

    #[tokio::test]
    async fn upgrade_receipt_loss_requery_matrix() {
        let unknown = format!(
            "错误：与后台的连接已中断，无法确认会话库是否已升级\n升级前的副本可能已保存到：{BACKUP}\n请执行 `lattice daemon restart` 检查会话库\n"
        );
        let mut store_error = LocalError::new(LocalErrorKind::StoreUnavailable, "模拟重查库错误");
        store_error.store = Some(Box::new(corruption()));
        let diagnostic = serde_json::to_string(&corruption()).unwrap();
        for (name, reply, code, out, err, archive, close) in [
            ("重查当前格式", format_reply(StoreFormatStatus::Current { version: 12 }), 0,
                format!("会话库已从版本 11 升级到版本 12\n升级前的副本已保存到：{BACKUP}\n"), String::new(), false, false),
            ("重查可升级", available(), 1, String::new(),
                "错误：与后台的连接已中断，会话库未升级\n若要重试，请加上 `--upgrade-store` 重新执行命令\n".into(), false, false),
            ("重查已有同名文件", format_reply(StoreFormatStatus::BackupExists { plan: StoreUpgradePlan {
                backup_path: "/tmp/requeried/lattice.redb.v11.bak".into(),
                ..plan()
            } }), 1, String::new(),
                "错误：与后台的连接已中断，会话库未升级\n若要重试，请将 /tmp/requeried/lattice.redb.v11.bak 移到其他目录，然后加上 `--upgrade-store` 重新执行命令\n".into(), false, false),
            ("重查硬切", format_reply(StoreFormatStatus::HardCut { info: hard_cut() }), 1, String::new(),
                "错误：无法升级会话库：不可逆硬切\n".into(), true, false),
            ("重查低于起点", format_reply(StoreFormatStatus::NoMigrationPath { info: below() }), 1, String::new(),
                "错误：会话库格式过旧，无法升级\n".into(), true, false),
            ("重查未初始化", format_reply(StoreFormatStatus::NotInitialized), 1, String::new(),
                format!("{unknown}详细信息：找不到会话库；{LOST_RECEIPT}\n"), false, false),
            ("重查高于支持版本", format_reply(StoreFormatStatus::NoMigrationPath { info: newer(13, 12) }), 1, String::new(),
                format!("{unknown}详细信息：会话库来自较新版本的 LATTICE；{LOST_RECEIPT}\n"), false, false),
            ("重查恢复错误", error_reply(LocalError::recovery(RecoveryCause::WorkerFailed)), 1, String::new(),
                format!("{unknown}详细信息：{LOST_RECEIPT}；session store recovery required\n"), false, false),
            ("重查传输错误", error_reply(LocalError::new(LocalErrorKind::Transport, "模拟重查传输失败")), 1, String::new(),
                format!("{unknown}详细信息：{LOST_RECEIPT}；模拟重查传输失败\n"), false, false),
            ("重查返回库诊断", error_reply(store_error), 1, String::new(),
                format!("{unknown}详细信息：{LOST_RECEIPT}；模拟重查库错误\n{diagnostic}\n"), false, false),
            ("后台停止", None, 1, String::new(),
                format!("{unknown}详细信息：{LOST_RECEIPT}；后台未运行；可执行 `lattice daemon start`（或 `systemctl --user start lattice`）启动，尚未安装用户服务时先执行 `lattice daemon install`（并请确认前端与后台的状态根一致）\n"), false, true),
        ] {
            let mut replies = vec![available(), None];
            if !close { replies.push(reply); }
            let mut case = Case::new(name, replies, if close { UPGRADE } else { REQUERY }, code, &[&out], &[&err]);
            case.close_after_replies = close;
            case.archive = archive;
            check_case(case).await;
        }
    }

    #[tokio::test]
    async fn store_query_and_non_transport_upgrade_errors() {
        for (name, kind, diagnostic) in [
            ("旧库", LocalErrorKind::StoreUnavailable, Some(legacy())),
            ("损坏", LocalErrorKind::StoreUnavailable, Some(corruption())),
            ("占用", LocalErrorKind::StoreUnavailable, None),
            ("繁忙", LocalErrorKind::Busy, None),
            ("停止", LocalErrorKind::Stopping, None),
        ] {
            let mut error = LocalError::new(kind, "模拟查询失败");
            let mut err = "错误：无法检查会话库格式\n详细信息：模拟查询失败\n".to_owned();
            if let Some(store) = &diagnostic {
                err.push_str(&format!("{}\n", serde_json::to_string(store).unwrap()));
            }
            error.store = diagnostic.map(Box::new);
            check_case(Case::new(
                name,
                vec![error_reply(error)],
                QUERY,
                1,
                &[],
                &[&err],
            ))
            .await;
        }
        check_case(Case::new(
            "查询断连",
            vec![None],
            QUERY,
            1,
            &[],
            &[&format!(
                "错误：无法检查会话库格式\n详细信息：{LOST_RECEIPT}\n"
            )],
        ))
        .await;
        let mut legacy_error = LocalError::new(LocalErrorKind::StoreUnavailable, "存在旧库");
        legacy_error.store = Some(Box::new(legacy()));
        let legacy_json = serde_json::to_string(&legacy()).unwrap();
        for (name, error, expected) in [
            (
                "并发升级",
                LocalError::new(
                    LocalErrorKind::StoreUnavailable,
                    "会话库正在升级，暂不接受访问会话库的请求",
                ),
                "错误：无法升级会话库\n详细信息：会话库正在升级，暂不接受访问会话库的请求\n"
                    .to_owned(),
            ),
            (
                "后台停止",
                LocalError::new(LocalErrorKind::Stopping, "后台正在停止，拒绝升级会话库"),
                "错误：无法升级会话库\n详细信息：后台正在停止，拒绝升级会话库\n".into(),
            ),
            (
                "升级线程失败",
                LocalError::recovery(RecoveryCause::WorkerFailed),
                format!(
                    "错误：无法确认会话库是否已升级\n升级前的副本可能已保存到：{BACKUP}\n请执行 `lattice daemon restart` 检查会话库\n详细信息：session store recovery required\n"
                ),
            ),
            (
                "升级发现旧库",
                legacy_error,
                format!("错误：无法升级会话库\n详细信息：存在旧库\n{legacy_json}\n"),
            ),
        ] {
            check_case(Case::new(
                name,
                vec![available(), error_reply(error)],
                UPGRADE,
                1,
                &[],
                &[&expected],
            ))
            .await;
        }
    }

    const IM_BACKUP: &str = "/tmp/im-ledger/ledger.v1.bak";

    fn im_plan() -> StoreUpgradePlan {
        StoreUpgradePlan {
            from_version: 1,
            to_version: 2,
            backup_path: IM_BACKUP.into(),
            old_backups: vec![],
        }
    }

    fn im_format_reply(status: StoreFormatStatus) -> Option<Value> {
        Some(json!({"response": "im_ledger_format", "value": status}))
    }

    fn im_upgrade_reply(result: StoreUpgradeResult, mount: Option<ImMountResult>) -> Option<Value> {
        Some(json!({
            "response": "upgrade_im_ledger",
            "value": lattice_local::ImLedgerUpgradeReply { result, mount }
        }))
    }

    async fn spawn_dual_mock_server(
        replies: Vec<Option<Value>>,
    ) -> (
        tempfile::TempDir,
        StateLayout,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let temp = tempfile::Builder::new()
            .prefix("ltc-im-upg-")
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
                let length = stream.read_u32().await.unwrap();
                let mut body = vec![0; length as usize];
                stream.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                operations.push(request["operation"].as_str().unwrap().to_owned());
                if let Some(reply) = replies.next().expect("收到计划外请求") {
                    let frame = serde_json::to_vec(&json!({
                        "message_id": 0,
                        "offset": 0,
                        "json_fragment": reply.to_string(),
                        "complete": true
                    }))
                    .unwrap();
                    stream.write_all(&magic).await.unwrap();
                    stream.write_u32(frame.len() as u32).await.unwrap();
                    stream.write_all(&frame).await.unwrap();
                }
            }
            assert_eq!(replies.len(), 0, "应消费全部预期响应");
            operations
        });
        (temp, layout, done, server)
    }

    #[tokio::test]
    async fn daemon_dual_store_progression_is_independent_and_combines_exit_codes() {
        // 1. 会话库受阻（低于起点 v10）时不阻断 IM 台账升级，最终退出 1
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                format_reply(StoreFormatStatus::NoMigrationPath { info: below() }),
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                im_upgrade_reply(
                    StoreUpgradeResult::Upgraded {
                        report: StoreUpgradeReport {
                            from_version: 1,
                            to_version: 2,
                            backup_path: IM_BACKUP.into(),
                            removed_old_backups: vec![],
                            cleanup_warnings: vec![],
                        },
                    },
                    Some(ImMountResult::Mounted),
                ),
            ])
            .await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Forbidden;
            let code = run_daemon_upgrade_flows(
                &LocalClient::new(layout.clone()),
                temp.path(),
                true,
                false,
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let ops = server.await.unwrap();
            assert_eq!(
                ops,
                vec!["store_format", "im_ledger_format", "upgrade_im_ledger"]
            );
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("IM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{IM_BACKUP}\n")
            );
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!(
                    "错误：会话库格式过旧，无法升级\n会话库保持原样，但当前版本的 LATTICE 无法读取已有会话\n若要开始使用新的会话库，请将 {} 重命名或移到其他位置\n新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除\n下次新建会话时，LATTICE 会自动创建新的会话库\n",
                    layout.lattice_root().join("lattice.redb").display()
                )
            );
        }

        // 2. 终端交互：拒绝会话库（n），确认 IM 台账（y）-> 仍独立完成 IM 台账升级，最终退出 1
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                available(),
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                im_upgrade_reply(
                    StoreUpgradeResult::Upgraded {
                        report: StoreUpgradeReport {
                            from_version: 1,
                            to_version: 2,
                            backup_path: IM_BACKUP.into(),
                            removed_old_backups: vec![],
                            cleanup_warnings: vec![],
                        },
                    },
                    Some(ImMountResult::Mounted),
                ),
            ])
            .await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Bytes(b"n\ny\n");
            let code = run_daemon_upgrade_flows(
                &LocalClient::new(layout),
                temp.path(),
                false,
                true,
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let ops = server.await.unwrap();
            assert_eq!(
                ops,
                vec!["store_format", "im_ledger_format", "upgrade_im_ledger"]
            );
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("IM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{IM_BACKUP}\n")
            );
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!(
                    "会话库需要从版本 11 升级到版本 12\n升级后，旧版本的 LATTICE 将无法读取会话库\n升级前的副本将保存到：{BACKUP}\n要现在升级会话库吗？[y/N] 会话库未升级，升级前无法使用会话\n若要升级，请加上 `--upgrade-store` 重新执行命令\nIM 台账需要从版本 1 升级到版本 2\n升级后，旧版本的 LATTICE 将无法读取 IM 台账\n升级前的副本将保存到：{IM_BACKUP}\n要现在升级 IM 台账吗？[y/N] "
                )
            );
        }

        // 3. IM 台账回执丢失且重查确认已是当前格式：触发一次尽力 im_reload 并返回退出码 0
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                format_reply(StoreFormatStatus::Current { version: 11 }),
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                None,
                im_format_reply(StoreFormatStatus::Current { version: 2 }),
                Some(json!({"response": "im_reload", "value": ImMountResult::Mounted})),
            ])
            .await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Forbidden;
            let code = run_daemon_upgrade_flows(
                &LocalClient::new(layout),
                temp.path(),
                true,
                false,
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let ops = server.await.unwrap();
            assert_eq!(
                ops,
                vec![
                    "store_format",
                    "im_ledger_format",
                    "upgrade_im_ledger",
                    "im_ledger_format",
                    "im_reload",
                ]
            );
            assert_eq!(code, ExitCode::SUCCESS);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("IM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{IM_BACKUP}\n")
            );
            assert!(err.is_empty());
        }
    }

    #[tokio::test]
    async fn daemon_dual_store_overlong_first_line_cannot_confirm_second_prompt() {
        // 1. 单行 258 字节 `b"n"*256 + b"y\n"`（后接 EOF）：第一题消费整行并拒绝，第二题看到 EOF 也拒绝，绝不发出 `upgrade_im_ledger`
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                available(),
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
            ])
            .await;
            let raw = [vec![b'n'; 256], b"y\n".to_vec()].concat();
            let mut input = io::BufReader::with_capacity(64, raw.as_slice());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_daemon_upgrade_flows(
                &LocalClient::new(layout),
                temp.path(),
                false,
                true,
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let ops = server.await.unwrap();
            assert_eq!(ops, vec!["store_format", "im_ledger_format"]);
            assert_eq!(code, ExitCode::FAILURE);
            assert!(out.is_empty());
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!(
                    "会话库需要从版本 11 升级到版本 12\n升级后，旧版本的 LATTICE 将无法读取会话库\n升级前的副本将保存到：{BACKUP}\n要现在升级会话库吗？[y/N] 会话库未升级，升级前无法使用会话\n若要升级，请加上 `--upgrade-store` 重新执行命令\nIM 台账需要从版本 1 升级到版本 2\n升级后，旧版本的 LATTICE 将无法读取 IM 台账\n升级前的副本将保存到：{IM_BACKUP}\n要现在升级 IM 台账吗？[y/N] \nIM 台账未升级，升级前无法使用 IM\n若要升级，请加上 `--upgrade-store` 重新执行命令\n"
                )
            );
        }

        // 2. 第一行 302 字节无效回答（以 `y\n` 结尾），第二行独立输入 `y\n`：第一题拒绝、第二题正常确认并升级 IM 台账
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                available(),
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                im_upgrade_reply(
                    StoreUpgradeResult::Upgraded {
                        report: StoreUpgradeReport {
                            from_version: 1,
                            to_version: 2,
                            backup_path: IM_BACKUP.into(),
                            removed_old_backups: vec![],
                            cleanup_warnings: vec![],
                        },
                    },
                    Some(ImMountResult::Mounted),
                ),
            ])
            .await;
            let raw = [vec![b'n'; 300], b"y\n".to_vec(), b"y\n".to_vec()].concat();
            let mut input = io::BufReader::with_capacity(64, raw.as_slice());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_daemon_upgrade_flows(
                &LocalClient::new(layout),
                temp.path(),
                false,
                true,
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let ops = server.await.unwrap();
            assert_eq!(
                ops,
                vec!["store_format", "im_ledger_format", "upgrade_im_ledger"]
            );
            assert_eq!(code, ExitCode::FAILURE);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("IM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{IM_BACKUP}\n")
            );
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!(
                    "会话库需要从版本 11 升级到版本 12\n升级后，旧版本的 LATTICE 将无法读取会话库\n升级前的副本将保存到：{BACKUP}\n要现在升级会话库吗？[y/N] 会话库未升级，升级前无法使用会话\n若要升级，请加上 `--upgrade-store` 重新执行命令\nIM 台账需要从版本 1 升级到版本 2\n升级后，旧版本的 LATTICE 将无法读取 IM 台账\n升级前的副本将保存到：{IM_BACKUP}\n要现在升级 IM 台账吗？[y/N] "
                )
            );
        }
    }

    #[tokio::test]
    async fn im_reload_upgrade_ledger_flow_covers_success_and_all_failure_messages() {
        // 1. NotInitialized / Current -> 静默返回 Ok(None)
        for status in [
            StoreFormatStatus::NotInitialized,
            StoreFormatStatus::Current { version: 2 },
        ] {
            let (temp, layout, done, server) =
                spawn_dual_mock_server(vec![im_format_reply(status)]).await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Forbidden;
            let res = run_im_ledger_reload_upgrade(
                &LocalClient::new(layout),
                temp.path(),
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            assert_eq!(server.await.unwrap(), vec!["im_ledger_format"]);
            assert_eq!(res, Ok(None));
            assert!(out.is_empty());
            assert!(err.is_empty());
        }

        // 2. UpgradeAvailable -> 非交互直接升级并返回附带的 mount 结果
        {
            let (temp, layout, done, server) = spawn_dual_mock_server(vec![
                im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                im_upgrade_reply(
                    StoreUpgradeResult::Upgraded {
                        report: StoreUpgradeReport {
                            from_version: 1,
                            to_version: 2,
                            backup_path: IM_BACKUP.into(),
                            removed_old_backups: vec![],
                            cleanup_warnings: vec![],
                        },
                    },
                    Some(ImMountResult::Mounted),
                ),
            ])
            .await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Forbidden;
            let res = run_im_ledger_reload_upgrade(
                &LocalClient::new(layout),
                temp.path(),
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            assert_eq!(
                server.await.unwrap(),
                vec!["im_ledger_format", "upgrade_im_ledger"]
            );
            assert_eq!(res, Ok(Some(ImMountResult::Mounted)));
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("IM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{IM_BACKUP}\n")
            );
            assert!(err.is_empty());
        }

        // 3. BackupExists / Transform 失败 / CommitOutcomeUnknown / BelowRetentionFloor / NewerThanSupported 均输出准确文案
        type ReloadFailureCase = (&'static str, Vec<Option<Value>>, fn(&Path) -> String);
        let cases: Vec<ReloadFailureCase> = vec![
            (
                "同名副本已存在",
                vec![im_format_reply(StoreFormatStatus::BackupExists {
                    plan: im_plan(),
                })],
                |_| {
                    format!(
                        "错误：已存在同名文件，无法保存升级前的副本\nIM 台账未升级，升级前无法使用 IM\n若要升级，请将 {IM_BACKUP} 移到其他目录，然后加上 `--upgrade-ledger` 重新执行命令\n"
                    )
                },
            ),
            (
                "转换台账数据失败",
                vec![
                    im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                    im_upgrade_reply(
                        StoreUpgradeResult::BeforeCommitFailed {
                            from_version: 1,
                            to_version: 2,
                            failed_version: 2,
                            stage: StoreUpgradeFailureStage::Transform,
                            backup_path: Some(IM_BACKUP.into()),
                            reason: "版本 1 台账不应包含 merged 相位".into(),
                            store: None,
                        },
                        None,
                    ),
                ],
                |_| {
                    format!(
                        "错误：升级失败，IM 台账和已有的副本保持原样\n升级前的副本已保存到：{IM_BACKUP}\n详细信息：转换台账数据出错（版本 2）：版本 1 台账不应包含 merged 相位\n"
                    )
                },
            ),
            (
                "提交结果未知",
                vec![
                    im_format_reply(StoreFormatStatus::UpgradeAvailable { plan: im_plan() }),
                    im_upgrade_reply(
                        StoreUpgradeResult::CommitOutcomeUnknown {
                            from_version: 1,
                            to_version: 2,
                            backup_path: IM_BACKUP.into(),
                            reason: "重同步失败".into(),
                            store: None,
                        },
                        None,
                    ),
                ],
                |_| {
                    format!(
                        "错误：无法确认 IM 台账是否已升级，所有副本都已保留\n升级前的副本已保存到：{IM_BACKUP}\n请执行 `lattice im reload --upgrade-ledger` 检查 IM 台账\n详细信息：重同步失败\n"
                    )
                },
            ),
            (
                "低于保留起点",
                vec![im_format_reply(StoreFormatStatus::NoMigrationPath {
                    info: StoreNoMigrationPathInfo {
                        found_version: 0,
                        supported_version: 2,
                        reason: StoreNoMigrationReason::BelowRetentionFloor { min_version: 1 },
                    },
                })],
                |ledger_path| {
                    format!(
                        "错误：IM 台账格式过旧，无法升级\nIM 台账保持原样，但当前版本的 LATTICE 无法读取已有 IM 台账\n若要开始使用新的 IM 台账，请将 {} 重命名或移到其他位置\n新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除\n下次记录 IM 消息时，LATTICE 会自动创建新的 IM 台账\n",
                        ledger_path.display()
                    )
                },
            ),
            (
                "高于支持版本",
                vec![im_format_reply(StoreFormatStatus::NoMigrationPath {
                    info: StoreNoMigrationPathInfo {
                        found_version: 9,
                        supported_version: 2,
                        reason: StoreNoMigrationReason::NewerThanSupported,
                    },
                })],
                |_| {
                    "错误：IM 台账来自较新版本的 LATTICE，无法使用\n请安装最新版本的 LATTICE\n"
                        .to_owned()
                },
            ),
        ];

        for (label, replies, expected_err) in cases {
            let (temp, layout, done, server) = spawn_dual_mock_server(replies).await;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut input = Input::Forbidden;
            let res = run_im_ledger_reload_upgrade(
                &LocalClient::new(layout.clone()),
                temp.path(),
                &mut input,
                &mut out,
                &mut err,
            )
            .await;
            let _ = done.send(());
            let _ = server.await.unwrap();
            assert_eq!(res, Err(ExitCode::FAILURE), "{label} 应返回失败退出码");
            assert!(out.is_empty(), "{label} 不应写 stdout");
            let ledger_path = layout.lattice_root().join("im/ledger");
            assert_eq!(
                String::from_utf8(err).unwrap(),
                expected_err(&ledger_path),
                "{label} stderr 完整输出不符"
            );
        }
    }
}
