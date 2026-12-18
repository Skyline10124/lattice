// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::sync::OnceLock;

mod commands;
mod help;
#[cfg(test)]
mod test_support;
use commands::{models, session as session_cmd};
use help::CliParseError;

pub(crate) const FRONTEND_BUILD_ID: &str = env!("LATTICE_BUILD_ID");

#[derive(Parser)]
#[command(name = "lattice")]
#[command(about = "LATTICE — 以会话为中心的 LLM 运行时")]
#[command(version = cli_version())]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(short, long, global = true, help = "以 JSON 或 JSONL 格式输出结果")]
    json: bool,

    #[arg(short, long, global = true, help = "输出详细日志")]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// 向会话提交一轮对话
    Run(session_cmd::SendArgs),
    /// 管理本地后台守护进程
    Daemon {
        #[command(subcommand)]
        action: commands::daemon::DaemonAction,
    },
    /// 管理内置 IM 网关与平台凭据
    Im {
        #[command(subcommand)]
        action: commands::im::ImAction,
    },
    /// 管理 provider 凭据
    Auth {
        #[command(subcommand)]
        action: commands::auth::AuthAction,
    },
    /// 查看可用模型或刷新元数据
    Models {
        /// 仅显示已完成凭据配置的模型
        #[arg(long)]
        auth: bool,
        /// 仅列出指定 provider 的模型
        #[arg(long, value_name = "provider", value_parser = help::parse_provider_id)]
        provider: Option<lattice_local::ProviderId>,
        #[command(subcommand)]
        action: Option<models::ModelsAction>,
    },
    /// 管理会话与对话上下文
    Session {
        #[command(subcommand)]
        action: session_cmd::SessionAction,
    },
    /// 打开终端交互界面
    Tui {
        /// 已有会话 ID 或唯一前缀，省略时新建会话
        #[arg(value_name = "会话ID")]
        session_id: Option<String>,
        /// 指定 Agent，省略会话 ID 时必填
        #[arg(
            long,
            value_name = "Agent",
            required_unless_present = "session_id",
            value_parser = help::parse_agent_name
        )]
        agent: Option<lattice_local::AgentName>,
        /// 设置 CXP 节点名单，用逗号分隔，空字符串表示清空
        #[arg(long, value_name = "名单", value_parser = crate::parse_nodes)]
        nodes: Option<std::vec::Vec<String>>,
    },
}

fn parse_nodes(raw: &str) -> Result<Vec<String>, std::convert::Infallible> {
    Ok(if raw.is_empty() {
        vec![]
    } else {
        raw.split(',').map(str::to_owned).collect()
    })
}

fn cli_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            format!(
                "{}（构建 {}，IPC 协议 {}）",
                env!("LATTICE_VERSION"),
                FRONTEND_BUILD_ID,
                lattice_local::current_protocol_version(),
            )
        })
        .as_str()
}

fn cli_command() -> clap::Command {
    help::localize_cli(Cli::command())
}

fn parse_cli(
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> Result<Cli, CliParseError> {
    let matches = cli_command().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    if let Some(Commands::Session {
        action: session_cmd::SessionAction::ContextOp(args),
    }) = &mut cli.command
    {
        session_cmd::populate_context_op_tokens(args, &matches);
    }
    if let Some(Commands::Models {
        auth,
        provider,
        action: Some(_),
    }) = &cli.command
        && (*auth || provider.is_some())
    {
        return Err(CliParseError::ModelsRefreshFilterConflict);
    }
    if cli.json {
        if let Some(Commands::Daemon { action }) = &cli.command
            && let Some(command) = action.json_unsupported_name()
        {
            return Err(CliParseError::JsonUnsupported(command));
        }
        if let Some(Commands::Im {
            action: commands::im::ImAction::Reload(args),
        }) = &cli.command
            && args.upgrade_ledger
        {
            return Err(CliParseError::ImReloadUpgradeJsonConflict);
        }
        if matches!(&cli.command, Some(Commands::Tui { .. })) {
            return Err(CliParseError::JsonUnsupported("tui"));
        }
    }
    Ok(cli)
}

pub(crate) fn option_value_arity(arg: &std::ffi::OsStr) -> usize {
    match arg.to_str() {
        Some(
            "--drain-timeout"
            | "--provider"
            | "--image"
            | "--session"
            | "--agent"
            | "--nodes"
            | "--model"
            | "--effort"
            | "--channel"
            | "--expected-position"
            | "--position"
            | "--omit-node"
            | "--omit-invocation"
            | "--strip-reasoning",
        ) => 1,
        Some("--replace-input" | "--replace-step" | "--replace-tool-result" | "--omit-image") => 2,
        Some("--replace-image") => 3,
        _ => 0,
    }
}

fn args_request_json(args: &[std::ffi::OsString]) -> bool {
    let mut iter = args
        .iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != "--");
    while let Some(arg) = iter.next() {
        let skip = option_value_arity(arg.as_os_str());
        if skip > 0 {
            for _ in 0..skip {
                let _ = iter.next();
            }
            continue;
        }
        let bytes = arg.as_encoded_bytes();
        if arg == "--json" || bytes.starts_with(b"--json=") {
            return true;
        }
        if bytes.len() > 1 && bytes[0] == b'-' && bytes[1] != b'-' && bytes[1..].contains(&b'j') {
            return true;
        }
    }
    false
}

/// 处理参数解析错误；对于标准帮助/版本显示返回 `None`，交由 `clap::Error::print` 输出。
fn render_cli_parse_error(
    args: &[std::ffi::OsString],
    parse_error: &CliParseError,
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) -> Option<u8> {
    if let CliParseError::Clap(error) = parse_error
        && matches!(
            error.kind(),
            clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
        )
    {
        return None;
    }

    let message = help::cli_error_message(args, parse_error);
    let has_json =
        matches!(parse_error, CliParseError::JsonUnsupported(_)) || args_request_json(args);
    if has_json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::json!({"type":"error", "kind":"bad_request", "message": message})
        );
    } else {
        let _ = writeln!(err, "错误：{message}");
    }
    Some(2)
}

fn main() -> std::process::ExitCode {
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = match parse_cli(raw_args.iter().cloned()) {
        Ok(cli) => cli,
        Err(parse_error) => {
            if let Some(code) = render_cli_parse_error(
                &raw_args,
                &parse_error,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            ) {
                return std::process::ExitCode::from(code);
            }
            if let CliParseError::Clap(error) = parse_error {
                let help = matches!(
                    error.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                );
                let _ = error.print();
                return std::process::ExitCode::from(if help { 0 } else { 2 });
            }
            return std::process::ExitCode::from(2);
        }
    };
    run_with_runtime(cli)
}

fn run_with_runtime(cli: Cli) -> std::process::ExitCode {
    let json = cli.json;
    let _ = lattice_local::init_logging(cli.verbose);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return commands::run::report_error(&error.into(), json),
    };
    let exit_code = runtime.block_on(async move {
        match run_commands(cli).await {
            Ok(exit_code) => exit_code,
            Err(error) => commands::run::report_error(&error, json),
        }
    });
    drop(runtime);
    exit_code
}

async fn run_commands(cli: Cli) -> Result<std::process::ExitCode> {
    match cli.command {
        Some(Commands::Run(args)) => {
            return session_cmd::run(
                session_cmd::SessionAction::Send(args),
                cli.json,
                cli.verbose,
            )
            .await;
        }
        Some(Commands::Daemon { action }) => {
            return commands::daemon::run(action, cli.json).await;
        }
        Some(Commands::Im { action }) => {
            return commands::im::run(action, cli.json).await;
        }
        Some(Commands::Auth { action }) => {
            return commands::auth::run(action, cli.json).await;
        }
        Some(Commands::Models {
            auth,
            provider,
            action,
        }) => {
            models::run(provider, auth, action, cli.json).await?;
        }
        Some(Commands::Session { action }) => {
            return session_cmd::run(action, cli.json, cli.verbose).await;
        }
        Some(Commands::Tui {
            session_id,
            agent,
            nodes,
        }) => {
            return lattice_tui::run(lattice_tui::TuiOptions {
                session_id,
                agent,
                node_names: nodes,
                session_dir: session_cmd::default_session_dir(),
                project_root: std::env::current_dir()?,
            })
            .await;
        }
        None => {
            let _ = cli_command().print_help();
            println!();
        }
    }

    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands, parse_cli};
    use clap::{CommandFactory, Parser};

    #[test]
    fn version_renders_build_identity_and_protocol() {
        let version = super::cli_command().render_version();
        assert_eq!(
            version,
            format!(
                "lattice {}（构建 {}，IPC 协议 {}）\n",
                env!("LATTICE_VERSION"),
                env!("LATTICE_BUILD_ID"),
                lattice_local::current_protocol_version(),
            )
        );
    }

    #[test]
    fn models_accepts_provider_and_auth_filters_and_documents_them() {
        let cli = Cli::try_parse_from([
            "lattice",
            "--json",
            "models",
            "--provider",
            "local",
            "--auth",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(
            matches!(cli.command, Some(Commands::Models { auth: true, provider: Some(provider), action: None }) if provider == "local")
        );
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("models")
            .unwrap()
            .render_help()
            .to_string();
        assert!(help.contains("--provider"));
        assert!(help.contains("--auth"));
    }

    #[test]
    fn models_refresh_is_separate_from_list_filters() {
        assert!(matches!(
            parse_cli(["lattice", "models", "refresh"]).unwrap().command,
            Some(Commands::Models {
                action: Some(crate::commands::models::ModelsAction::Refresh),
                ..
            })
        ));
        for args in [
            vec!["lattice", "models", "--auth", "refresh"],
            vec!["lattice", "models", "--provider", "anthropic", "refresh"],
            vec!["lattice", "models", "refresh", "--auth"],
        ] {
            assert!(parse_cli(args).is_err());
        }
    }

    #[test]
    fn models_refresh_accepts_global_flags_before_and_after_the_subcommand() {
        for flag in ["--json", "--verbose"] {
            for args in [
                vec!["lattice", flag, "models", "refresh"],
                vec!["lattice", "models", flag, "refresh"],
                vec!["lattice", "models", "refresh", flag],
            ] {
                let cli = parse_cli(args).unwrap();
                assert_eq!(cli.json, flag == "--json");
                assert_eq!(cli.verbose, flag == "--verbose");
                assert!(matches!(
                    cli.command,
                    Some(Commands::Models {
                        action: Some(crate::commands::models::ModelsAction::Refresh),
                        ..
                    })
                ));
            }
        }
    }

    #[test]
    fn auth_surface_accepts_only_provider_arguments_and_lists_commands() {
        for args in [
            vec!["auth", "set", "openai"],
            vec!["auth", "remove", "openai"],
            vec!["auth", "status"],
            vec!["auth", "login", "chatgpt"],
            vec!["auth", "logout", "chatgpt"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("lattice").chain(args)).is_ok());
        }
        for args in [
            vec!["auth", "set"],
            vec!["auth", "set", "openai", "key"],
            vec!["auth", "login", "openai"],
            vec!["auth", "logout", "openai"],
            vec!["auth", "login", "chatgpt", "secret"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("lattice").chain(args)).is_err());
        }
        use clap::CommandFactory;
        let mut command = Cli::command();
        let auth = command
            .find_subcommand_mut("auth")
            .unwrap()
            .render_long_help()
            .to_string();
        for word in ["set", "remove", "status", "login", "logout"] {
            assert!(auth.contains(word));
        }
    }

    #[test]
    fn r2_send_run_and_node_surface() {
        for command in [vec!["session", "send"], vec!["run"]] {
            for tail in [
                vec!["hello", "--agent", "coder"],
                vec!["hello", "--session", "abcd"],
            ] {
                let mut args = vec!["lattice"];
                args.extend(command.clone());
                args.extend(tail);
                let cli = Cli::try_parse_from(&args).unwrap();
                let choices = match cli.command.unwrap() {
                    Commands::Run(args)
                    | Commands::Session {
                        action: super::session_cmd::SessionAction::Send(args),
                    } => args,
                    _ => panic!("expected submission"),
                };
                assert_eq!(choices.model, None);
                assert_eq!(choices.effort, None);
                for effort in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
                    let mut explicit = args.clone();
                    explicit.extend(["--model", "unregistered/org/model", "--effort", effort]);
                    let cli = Cli::try_parse_from(&explicit).unwrap();
                    let choices = match cli.command.unwrap() {
                        Commands::Run(args)
                        | Commands::Session {
                            action: super::session_cmd::SessionAction::Send(args),
                        } => args,
                        _ => panic!("expected submission"),
                    };
                    assert_eq!(
                        choices.model.as_ref().map(ToString::to_string).as_deref(),
                        Some("unregistered/org/model")
                    );
                    assert_eq!(choices.effort.unwrap().as_str(), effort);
                }
                for (flag, value) in [
                    ("--model", "missing-slash"),
                    ("--model", "local/"),
                    ("--model", "Bad/model"),
                    ("--model", "local/control\n"),
                    ("--effort", "none"),
                    ("--effort", "default"),
                    ("--effort", "HIGH"),
                    ("--effort", " high"),
                ] {
                    let mut invalid = args.clone();
                    invalid.extend([flag, value]);
                    assert_eq!(
                        Cli::try_parse_from(&invalid).err().unwrap().kind(),
                        clap::error::ErrorKind::ValueValidation,
                        "{invalid:?}"
                    );
                }
            }
            let mut missing_agent = vec!["lattice"];
            missing_agent.extend(command.clone());
            missing_agent.extend(["hello", "--model", "local/model", "--effort", "off"]);
            assert_eq!(
                Cli::try_parse_from(missing_agent).err().unwrap().kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );

            let image_only = Cli::try_parse_from(
                ["lattice"]
                    .into_iter()
                    .chain(command.clone())
                    .chain(["--image", "a.png", "--agent", "coder"]),
            )
            .expect("只传 --image 与 --agent 时应可解析");
            let image_only = match image_only.command.unwrap() {
                Commands::Run(args)
                | Commands::Session {
                    action: super::session_cmd::SessionAction::Send(args),
                } => args,
                _ => panic!("预期为提交命令"),
            };
            assert_eq!(image_only.prompt, None, "只传 --image 时 prompt 应为 None");
            assert_eq!(image_only.images, vec![std::path::PathBuf::from("a.png")]);

            let text_and_images =
                Cli::try_parse_from(["lattice"].into_iter().chain(command.clone()).chain([
                    "hello", "--image", "a.png", "--image", "b.png", "--agent", "coder",
                ]))
                .expect("文本与多张 --image 应可解析");
            let text_and_images = match text_and_images.command.unwrap() {
                Commands::Run(args)
                | Commands::Session {
                    action: super::session_cmd::SessionAction::Send(args),
                } => args,
                _ => panic!("预期为提交命令"),
            };
            assert_eq!(text_and_images.prompt.as_deref(), Some("hello"));
            assert_eq!(
                text_and_images.images,
                vec![
                    std::path::PathBuf::from("a.png"),
                    std::path::PathBuf::from("b.png"),
                ],
                "多张图片必须按命令行出现顺序保留"
            );

            let neither = Cli::try_parse_from(
                ["lattice"]
                    .into_iter()
                    .chain(command.clone())
                    .chain(["--agent", "coder"]),
            )
            .err()
            .expect("既没有文本也没有 --image 时必须解析失败");
            assert_eq!(
                neither.kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );

            let mut root = super::cli_command();
            let mut subcommand = &mut root;
            for name in command {
                subcommand = subcommand.find_subcommand_mut(name).unwrap();
            }
            let help = subcommand.render_long_help().to_string();
            for text in [
                "--image <路径>",
                "--model <模型>",
                "--effort <档位>",
                "<provider>/<model>",
                "省略时继承",
                "off/minimal/low/medium/high/xhigh/max",
            ] {
                assert!(help.contains(text), "missing {text}: {help}");
            }
        }
        for node in ["0", "18446744073709551615"] {
            assert!(Cli::try_parse_from(["lattice", "session", "rewind", "abcd", node]).is_ok());
        }
        for node in ["-1", "+1", "ff00", "18446744073709551616"] {
            assert!(Cli::try_parse_from(["lattice", "session", "rewind", "abcd", node]).is_err());
        }
        assert!(
            Cli::try_parse_from([
                "lattice",
                "session",
                "turn",
                "10000000-0000-4000-8000-000000000001"
            ])
            .is_ok()
        );
    }

    // -- Help text boundary test --

    #[test]
    fn cli_surface_tui_requires_agent_only_without_session() {
        assert!(Cli::try_parse_from(["lattice", "tui"]).is_err());
        assert!(Cli::try_parse_from(["lattice", "tui", "--agent", "coder"]).is_ok());
        let cli = Cli::try_parse_from(["lattice", "tui", "abcd", "--nodes", ""]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Tui {
                session_id: Some(_),
                agent: None,
                nodes: Some(names),
            }) if names.is_empty()
        ));
    }

    #[test]
    fn top_level_subcommands_exclude_removed_audit_and_lancet() {
        let command = Cli::command();
        assert_eq!(
            command
                .get_subcommands()
                .map(|c| c.get_name())
                .collect::<Vec<_>>(),
            ["run", "daemon", "im", "auth", "models", "session", "tui"]
        );
        assert!(Cli::try_parse_from(["lattice", "audit"]).is_err());
        assert!(Cli::try_parse_from(["lattice", "lancet"]).is_err());
    }

    #[test]
    fn all_commands_expose_concise_chinese_help_without_english_boilerplate() {
        fn check_command(cmd: &mut clap::Command, path: &[String]) {
            let label = if path.is_empty() {
                "lattice".to_owned()
            } else {
                format!("lattice {}", path.join(" "))
            };
            let short_help = cmd.render_help().to_string();
            let mut short_argv = vec!["lattice".to_owned()];
            short_argv.extend(path.iter().cloned());
            short_argv.push("-h".to_owned());
            let mut long_argv = vec!["lattice".to_owned()];
            long_argv.extend(path.iter().cloned());
            long_argv.push("--help".to_owned());
            let short_flag_help = super::cli_command()
                .try_get_matches_from(&short_argv)
                .unwrap_err()
                .to_string();
            let long_flag_help = super::cli_command()
                .try_get_matches_from(&long_argv)
                .unwrap_err()
                .to_string();
            assert_eq!(
                short_flag_help, long_flag_help,
                "{label} 的 -h 与 --help 应输出完全一致的简短版本"
            );
            assert_eq!(
                short_flag_help, short_help,
                "{label} 的 -h 输出应与 render_help 一致"
            );

            assert!(
                short_help.contains("用法：lattice"),
                "{label} 缺少中文用法行：{short_help}"
            );
            assert!(
                short_help.contains("选项：") && short_help.contains("-h, --help"),
                "{label} 缺少选项与帮助说明：{short_help}"
            );
            assert!(
                short_help.contains("显示帮助"),
                "{label} 缺少中文显示帮助：{short_help}"
            );
            for forbidden in [
                "Usage:",
                "Commands:",
                "Arguments:",
                "Options:",
                "Print help",
                "Print version",
                "Verbose logging",
                "Emit JSONL",
                "[default:",
                "[possible values:",
                "[OPTIONS]",
            ] {
                assert!(
                    !short_help.contains(forbidden),
                    "{label} 不应残留英文帮助模板 `{forbidden}`：{short_help}"
                );
            }
            assert!(
                cmd.get_subcommands().all(|sub| sub.get_name() != "help"),
                "{label} 应统一禁用 help 子命令"
            );

            // 非跳过参数均应具备简短说明，避免帮助中出现空白描述行。
            for arg in cmd.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                assert!(
                    arg.get_help().is_some(),
                    "{label} 的参数 `{}` 缺少帮助说明",
                    arg.get_id()
                );
            }

            // 不支持 --json 的命令隐藏 --json；其余命令包含 --json 且全局选项排在末尾。
            let unsupported_json = matches!(
                path.iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["daemon", "install"] | ["daemon", "start"] | ["daemon", "restart"] | ["tui"]
            );
            if unsupported_json {
                assert!(
                    !short_help.contains("-j, --json"),
                    "{label} 不支持 --json，不应在选项列表中展示：{short_help}"
                );
            } else {
                let json_pos = short_help
                    .find("-j, --json")
                    .unwrap_or_else(|| panic!("{label} 应包含 -j, --json：{short_help}"));
                let verbose_pos = short_help
                    .find("-v, --verbose")
                    .unwrap_or_else(|| panic!("{label} 应包含 -v, --verbose：{short_help}"));
                let help_pos = short_help
                    .find("-h, --help")
                    .unwrap_or_else(|| panic!("{label} 应包含 -h, --help：{short_help}"));
                assert!(
                    json_pos < verbose_pos && verbose_pos < help_pos,
                    "{label} 全局选项应按 -j/-v/-h 顺序排布：{short_help}"
                );
            }

            // auth 帮助中不硬编码 ChatGPT。
            if path.first().map(String::as_str) == Some("auth") {
                assert!(
                    !short_help.contains("ChatGPT") && !short_help.contains("chatgpt"),
                    "{label} 帮助不应写死 ChatGPT：{short_help}"
                );
            }

            let sub_names: Vec<String> = cmd
                .get_subcommands()
                .map(|sub| sub.get_name().to_owned())
                .collect();
            for name in sub_names {
                let mut child_path = path.to_vec();
                child_path.push(name.clone());
                let sub = cmd.find_subcommand_mut(&name).unwrap();
                check_command(sub, &child_path);
            }
        }

        let mut root = super::cli_command();
        let top_help = root.render_help().to_string();
        assert!(
            !top_help.contains("ChatGPT"),
            "顶层帮助不应在 auth 项中写死 ChatGPT：{top_help}"
        );
        check_command(&mut root, &[]);
    }

    #[test]
    fn im_subcommands_expose_chinese_help_and_redact_parse_errors_in_text_and_json() {
        let mut root = super::cli_command();
        let top_help = root.render_help().to_string();
        assert!(
            top_help.contains("管理内置 IM 网关与平台凭据"),
            "顶层 lattice --help 列表应包含中文 im 摘要：{top_help}"
        );

        let im = root.find_subcommand_mut("im").unwrap();
        assert_eq!(
            im.get_subcommands()
                .map(|c| c.get_name())
                .collect::<Vec<_>>(),
            ["auth", "reload"]
        );
        let im_help = im.render_help().to_string();
        for expected in [
            "管理内置 IM 网关与平台凭据",
            "用法：lattice im [选项] <命令>",
            "命令：",
            "auth",
            "reload",
            "选项：",
            "显示帮助",
        ] {
            assert!(
                im_help.contains(expected),
                "im --help 缺少 `{expected}`：{im_help}"
            );
        }

        let reload_help = im
            .find_subcommand_mut("reload")
            .unwrap()
            .render_help()
            .to_string();
        assert!(reload_help.contains("用法：lattice im reload [选项]"));

        let auth = im.find_subcommand_mut("auth").unwrap();
        assert_eq!(
            auth.get_subcommands()
                .map(|c| c.get_name())
                .collect::<Vec<_>>(),
            ["set", "remove", "status"]
        );
        let auth_help = auth.render_help().to_string();
        for expected in [
            "管理 IM 平台凭据",
            "用法：lattice im auth [选项] <命令>",
            "命令：",
            "set",
            "remove",
            "status",
        ] {
            assert!(
                auth_help.contains(expected),
                "im auth --help 缺少 `{expected}`：{auth_help}"
            );
        }

        for (leaf, expected_usage) in [
            ("set", "用法：lattice im auth set [选项] <平台>"),
            ("remove", "用法：lattice im auth remove [选项] <平台>"),
            ("status", "用法：lattice im auth status [选项]"),
        ] {
            let leaf_help = auth
                .find_subcommand_mut(leaf)
                .unwrap()
                .render_help()
                .to_string();
            assert!(
                leaf_help.contains(expected_usage),
                "im auth {leaf} --help 缺少 `{expected_usage}`：{leaf_help}"
            );
        }

        for valid in [
            vec!["lattice", "im", "reload"],
            vec!["lattice", "--json", "im", "reload"],
            vec!["lattice", "im", "auth", "status"],
            vec!["lattice", "im", "auth", "set", "telegram"],
            vec!["lattice", "im", "auth", "remove", "telegram"],
        ] {
            assert!(parse_cli(valid.clone()).is_ok(), "{valid:?} 应可正常解析");
        }

        let secret = "777888999:AAH_SUPER_SECRET_BOT_TOKEN_DO_NOT_ECHO";
        for (args, expected_help_hint) in [
            (vec!["lattice", "im"], "lattice im --help"),
            (vec!["lattice", "im", secret], "lattice im --help"),
            (
                vec!["lattice", "im", "reload", secret],
                "lattice im reload --help",
            ),
            (vec!["lattice", "im", "auth"], "lattice im auth --help"),
            (
                vec!["lattice", "im", "auth", secret],
                "lattice im auth --help",
            ),
            (
                vec!["lattice", "im", "auth", "set"],
                "lattice im auth set --help",
            ),
            (
                vec!["lattice", "im", "auth", "set", "telegram", secret],
                "lattice im auth set --help",
            ),
            (
                vec![
                    "lattice",
                    "im",
                    "auth",
                    "set",
                    "telegram",
                    "--unknown",
                    secret,
                ],
                "lattice im auth set --help",
            ),
            (
                vec!["lattice", "help", "im", "auth", "set", secret],
                "lattice im auth set --help",
            ),
            (
                vec!["lattice", "im", "help", "auth", secret],
                "lattice im auth --help",
            ),
        ] {
            // 文本模式
            let os_args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            let err = super::parse_cli(os_args.iter().cloned())
                .err()
                .expect("非法 im 参数应解析失败");
            let mut out = Vec::new();
            let mut stderr = Vec::new();
            let code = super::render_cli_parse_error(&os_args, &err, &mut out, &mut stderr);
            assert_eq!(code, Some(2), "{args:?} 文本模式应退出 2");
            assert!(out.is_empty(), "{args:?} 文本模式标准输出应为空");
            let err_str = String::from_utf8(stderr).unwrap();
            assert!(
                !err_str.contains(secret),
                "{args:?} 文本错误严禁回显秘密：{err_str}"
            );
            assert!(
                err_str.starts_with("错误：") && err_str.contains(expected_help_hint),
                "{args:?} 文本错误应输出中文提示 `{expected_help_hint}`，实际：{err_str}"
            );

            // JSON 模式
            let mut json_vec = vec!["lattice", "--json"];
            json_vec.extend_from_slice(&args[1..]);
            let json_os_args: Vec<std::ffi::OsString> = json_vec.iter().map(Into::into).collect();
            let json_err = super::parse_cli(json_os_args.iter().cloned())
                .err()
                .expect("非法 --json im 参数应解析失败");
            let mut json_out = Vec::new();
            let mut json_stderr = Vec::new();
            let json_code = super::render_cli_parse_error(
                &json_os_args,
                &json_err,
                &mut json_out,
                &mut json_stderr,
            );
            assert_eq!(json_code, Some(2), "{json_vec:?} JSON 模式应退出 2");
            assert!(
                json_stderr.is_empty(),
                "{json_vec:?} JSON 模式标准错误应为空"
            );
            let stdout = String::from_utf8(json_out).unwrap();
            assert!(
                !stdout.contains(secret),
                "{json_vec:?} JSON 错误严禁回显秘密：{stdout}"
            );
            let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
            assert_eq!(parsed["type"], "error");
            assert_eq!(parsed["kind"], "bad_request");
            let msg = parsed["message"].as_str().unwrap();
            assert!(
                msg.contains(expected_help_hint) && !msg.contains("invalid command"),
                "{json_vec:?} JSON 错误消息应为中文且包含 `{expected_help_hint}`，实际：{msg}"
            );
        }
    }

    #[test]
    fn daemon_subcommands_expose_status_stop_and_install_with_chinese_help() {
        let mut root = super::cli_command();
        let top_help = root.render_help().to_string();
        assert!(
            top_help.contains("管理本地后台守护进程"),
            "顶层 lattice --help 列表中 daemon 应为中文摘要：{top_help}"
        );

        let daemon = root.find_subcommand_mut("daemon").unwrap();
        assert_eq!(
            daemon
                .get_subcommands()
                .map(|c| c.get_name())
                .collect::<Vec<_>>(),
            ["status", "start", "restart", "stop", "install"],
            "lattice daemon 应仅暴露 status、start、restart、stop 与 install，不包含 serve"
        );
        let daemon_help = daemon.render_help().to_string();
        for expected in [
            "管理本地后台守护进程",
            "用法：lattice daemon [选项] <命令>",
            "命令：",
            "status",
            "start",
            "restart",
            "stop",
            "install",
            "选项：",
            "显示帮助",
        ] {
            assert!(
                daemon_help.contains(expected),
                "daemon --help 缺少 `{expected}`：{daemon_help}"
            );
        }

        let install_help = daemon
            .find_subcommand_mut("install")
            .unwrap()
            .render_help()
            .to_string();
        for expected in [
            "用法：lattice daemon install [选项]",
            "--drain-timeout <时长>",
            "-h, --help",
            "显示帮助",
        ] {
            assert!(
                install_help.contains(expected),
                "install --help 缺少 `{expected}`：{install_help}"
            );
        }
        assert!(
            !install_help.contains("-j, --json"),
            "install --help 不应包含 `-j, --json`：{install_help}"
        );

        assert!(
            parse_cli(["lattice", "daemon", "serve"]).is_err(),
            "lattice daemon serve 应被拒绝"
        );
        assert!(parse_cli(["lattice", "daemon", "status"]).is_ok());
        assert!(parse_cli(["lattice", "daemon", "start"]).is_ok());
        assert!(parse_cli(["lattice", "daemon", "restart"]).is_ok());
        assert!(parse_cli(["lattice", "daemon", "stop"]).is_ok());
        assert!(parse_cli(["lattice", "daemon", "install"]).is_ok());
        assert!(parse_cli(["lattice", "daemon", "install", "--drain-timeout", "30s"]).is_ok());
        assert!(parse_cli(["lattice", "--json", "daemon", "install"]).is_err());
        assert!(parse_cli(["lattice", "--json", "daemon", "start"]).is_err());
        assert!(parse_cli(["lattice", "--json", "daemon", "restart"]).is_err());
        assert!(parse_cli(["lattice", "--json", "tui", "--agent", "coder"]).is_err());
        assert!(parse_cli(["lattice", "tui", "abcd", "--json"]).is_err());
    }

    #[test]
    fn json_errors_and_unsupported_json_commands_are_chinese_shaped_and_redacted() {
        let secret = "sk-live-secret-should-not-leak-98765";
        for (args, expected_substr) in [
            (vec!["lattice", "--json", "daemon"], "缺少子命令"),
            (
                vec!["lattice", "--json", "daemon", "status", "--bad"],
                "未知参数",
            ),
            (vec!["lattice", "-j", "daemon", "serve"], "未知子命令"),
            (
                vec!["lattice", "daemon", "install", "--json"],
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "--json", "daemon", "install"],
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "-vj", "daemon", "install"],
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "daemon", "start", "--json"],
                "`lattice daemon start` 不支持 `--json`",
            ),
            (
                vec!["lattice", "--json", "daemon", "start"],
                "`lattice daemon start` 不支持 `--json`",
            ),
            (
                vec!["lattice", "daemon", "restart", "--json"],
                "`lattice daemon restart` 不支持 `--json`",
            ),
            (
                vec!["lattice", "-j", "daemon", "restart"],
                "`lattice daemon restart` 不支持 `--json`",
            ),
            (
                vec!["lattice", "tui", "--agent", "coder", "--json"],
                "`lattice tui` 不支持 `--json`",
            ),
            (
                vec!["lattice", "--json", "tui", "--agent", "coder"],
                "`lattice tui` 不支持 `--json`",
            ),
            (
                vec!["lattice", "-vj", "tui", "abcd"],
                "`lattice tui` 不支持 `--json`",
            ),
            (
                vec!["lattice", "--json", "daemon", "status", secret],
                "未知参数",
            ),
            (vec!["lattice", "--json", "daemon", secret], "未知子命令"),
            (
                vec![
                    "lattice",
                    "--json",
                    "daemon",
                    "install",
                    "--drain-timeout",
                    secret,
                ],
                "排空时长",
            ),
            (
                vec!["lattice", "--json", "auth", "set", "openai", secret],
                "lattice auth set --help",
            ),
            (
                vec!["lattice", "--json", "models", "--auth", "refresh"],
                "models refresh",
            ),
        ] {
            let os_args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            let err = super::parse_cli(os_args.iter().cloned())
                .err()
                .expect("非法参数应解析失败");
            let mut out = Vec::new();
            let mut stderr = Vec::new();
            let code = super::render_cli_parse_error(&os_args, &err, &mut out, &mut stderr);
            assert_eq!(code, Some(2), "{args:?} 应退出 2");
            assert!(stderr.is_empty(), "{args:?} JSON 模式下标准错误应为空");
            let stdout = String::from_utf8(out).unwrap();
            assert!(
                !stdout.contains(secret),
                "{args:?} 错误输出不得回显敏感输入：{stdout}"
            );
            let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
            let obj = parsed.as_object().expect("应输出 JSON 对象");
            assert_eq!(obj.len(), 3, "JSON 错误结构字段数不变：{parsed}");
            assert_eq!(parsed["type"], "error");
            assert_eq!(parsed["kind"], "bad_request");
            let msg = parsed["message"].as_str().expect("message 应为字符串");
            assert!(
                msg.contains(expected_substr) && !msg.contains("invalid command"),
                "{args:?} 期望包含 `{expected_substr}` 且无英文回退，实际：{msg}"
            );
        }

        // 文本模式下 auth 同样以中文报错且严禁回显秘密。
        let auth_text_args: Vec<std::ffi::OsString> = ["lattice", "auth", "set", "openai", secret]
            .iter()
            .map(Into::into)
            .collect();
        let auth_err = super::parse_cli(auth_text_args.iter().cloned())
            .err()
            .unwrap();
        let mut auth_out = Vec::new();
        let mut auth_stderr = Vec::new();
        assert_eq!(
            super::render_cli_parse_error(
                &auth_text_args,
                &auth_err,
                &mut auth_out,
                &mut auth_stderr
            ),
            Some(2)
        );
        assert!(auth_out.is_empty());
        let auth_err_str = String::from_utf8(auth_stderr).unwrap();
        assert!(!auth_err_str.contains(secret));
        assert!(
            auth_err_str.starts_with("错误：") && auth_err_str.contains("lattice auth set --help"),
            "auth 文本错误应输出中文提示，实际：{auth_err_str}"
        );
    }

    #[test]
    fn send_and_context_domain_cli_flags_and_json_detection() {
        use super::session_cmd::{RawContextOpToken, SessionAction};

        // 1. SendArgs (--channel / --expected-position) 在 run 与 session send 保持一致。
        for command in [vec!["run"], vec!["session", "send"]] {
            let cli = parse_cli(["lattice"].into_iter().chain(command.clone()).chain([
                "你好",
                "--session",
                "abcd",
                "--channel",
                "ci/review",
                "--nodes",
                "a,b",
                "--expected-position",
                "0",
            ]))
            .expect("带 --session、--channel 与 --expected-position 0 应可解析");
            let args = match cli.command.unwrap() {
                Commands::Run(args)
                | Commands::Session {
                    action: SessionAction::Send(args),
                } => args,
                _ => panic!("预期为 SendArgs"),
            };
            assert_eq!(args.channel.as_str(), "ci/review");
            assert_eq!(args.nodes.unwrap(), ["a", "b"]);
            assert_eq!(args.expected_position, Some(lattice_local::NodeId(0)));

            // 不带 --session 时 --expected-position 必须被 clap 拒绝（退出码 2）。
            let err = parse_cli(["lattice"].into_iter().chain(command.clone()).chain([
                "你好",
                "--agent",
                "coder",
                "--expected-position",
                "0",
            ]))
            .err()
            .expect("无 --session 时传入 --expected-position 必须解析失败");
            assert!(matches!(
                err,
                super::CliParseError::Clap(ref e)
                    if e.kind() == clap::error::ErrorKind::MissingRequiredArgument
            ));

            // 拒绝非法 NodeId（含前导 '+'）。
            for bad_pos in ["-1", "+1", "ff00", "18446744073709551616"] {
                assert!(
                    parse_cli(["lattice"].into_iter().chain(command.clone()).chain([
                        "你好",
                        "--session",
                        "abcd",
                        "--expected-position",
                        bad_pos
                    ]),)
                    .is_err(),
                    "非法 --expected-position `{bad_pos}` 必须被拒绝"
                );
            }
        }

        // 2. session feed / trigger / inspect 参数解析。
        let feed_cli = parse_cli([
            "lattice",
            "session",
            "feed",
            "abcd",
            "补充信息",
            "--image",
            "a.png",
            "--channel",
            "cron",
            "--expected-position",
            "3",
        ])
        .expect("session feed 应可解析");
        match feed_cli.command.unwrap() {
            Commands::Session {
                action: SessionAction::Feed(args),
            } => {
                assert_eq!(args.session_id, "abcd");
                assert_eq!(args.prompt.as_deref(), Some("补充信息"));
                assert_eq!(args.images, vec![std::path::PathBuf::from("a.png")]);
                assert_eq!(args.channel.as_str(), "cron");
                assert_eq!(args.expected_position, Some(lattice_local::NodeId(3)));
            }
            _ => panic!("预期为 SessionAction::Feed"),
        }
        assert!(
            parse_cli(["lattice", "session", "feed", "abcd"]).is_err(),
            "session feed 既无正文又无 --image 时必须失败"
        );
        assert!(
            parse_cli(["lattice", "session", "feed", "abcd", "--image", "only.png"]).is_ok(),
            "session feed 仅传 --image 时应可解析"
        );

        let trigger_cli = parse_cli([
            "lattice",
            "session",
            "trigger",
            "abcd",
            "--channel",
            "cron/nightly",
            "--expected-position",
            "5",
            "--agent",
            "coder",
            "--model",
            "local/test-model",
            "--effort",
            "low",
        ])
        .expect("session trigger 应可解析");
        match trigger_cli.command.unwrap() {
            Commands::Session {
                action: SessionAction::Trigger(args),
            } => {
                assert_eq!(args.session_id, "abcd");
                assert_eq!(args.channel.as_str(), "cron/nightly");
                assert_eq!(args.expected_position, Some(lattice_local::NodeId(5)));
                assert_eq!(args.agent.as_ref().map(|a| a.as_str()), Some("coder"));
                assert_eq!(
                    args.model.as_ref().map(ToString::to_string).as_deref(),
                    Some("local/test-model")
                );
                assert_eq!(args.effort, Some(lattice_local::Effort::Low));
            }
            _ => panic!("预期为 SessionAction::Trigger"),
        }

        let inspect_cli = parse_cli(["lattice", "session", "inspect", "abcd", "--position", "7"])
            .expect("session inspect 应可解析");
        assert!(matches!(
            inspect_cli.command,
            Some(Commands::Session {
                action: SessionAction::Inspect {
                    ref session_id,
                    position: Some(lattice_local::NodeId(7)),
                }
            }) if session_id == "abcd"
        ));
        assert!(
            parse_cli(["lattice", "session", "inspect", "abcd", "--position", "+1"]).is_err(),
            "session inspect --position 必须拒绝前导 '+'"
        );

        // 3. session context-op 严格保留编辑标志与 --image 的命令行出现顺序。
        let inv = "10000000-0000-4000-8000-000000000001";
        let op_cli = parse_cli([
            "lattice",
            "session",
            "context-op",
            "abcd",
            "--omit-node",
            "1",
            "--replace-input",
            "2",
            "新输入",
            "--image",
            "x.png",
            "--image",
            "y.png",
            "--strip-reasoning",
            "3",
            "--replace-step",
            "4",
            "压缩结论",
            "--omit-invocation",
            inv,
            "--replace-tool-result",
            inv,
            "精简结果",
            "--omit-image",
            "5",
            "@a.png",
            "--replace-image",
            "6",
            "@b.png",
            "图片摘要",
            "--channel",
            "cli/op",
            "--expected-position",
            "9",
        ])
        .expect("session context-op 组合标志应可解析");
        match op_cli.command.unwrap() {
            Commands::Session {
                action: SessionAction::ContextOp(args),
            } => {
                assert_eq!(args.channel.as_str(), "cli/op");
                assert_eq!(args.expected_position, Some(lattice_local::NodeId(9)));
                assert_eq!(
                    args.ordered_tokens,
                    vec![
                        RawContextOpToken::OmitNode(lattice_local::NodeId(1)),
                        RawContextOpToken::ReplaceInput {
                            node: "2".into(),
                            text: "新输入".into(),
                        },
                        RawContextOpToken::Image(std::path::PathBuf::from("x.png")),
                        RawContextOpToken::Image(std::path::PathBuf::from("y.png")),
                        RawContextOpToken::StripReasoning(lattice_local::NodeId(3)),
                        RawContextOpToken::ReplaceStep {
                            node: "4".into(),
                            text: "压缩结论".into(),
                        },
                        RawContextOpToken::OmitInvocation(
                            lattice_local::InvocationId::parse(inv).unwrap()
                        ),
                        RawContextOpToken::ReplaceToolResult {
                            invocation: inv.into(),
                            text: "精简结果".into(),
                        },
                        RawContextOpToken::OmitImage {
                            node: "5".into(),
                            image: "@a.png".into(),
                        },
                        RawContextOpToken::ReplaceImage {
                            node: "6".into(),
                            image: "@b.png".into(),
                            text: "图片摘要".into(),
                        },
                    ]
                );
            }
            _ => panic!("预期为 SessionAction::ContextOp"),
        }

        // 4. args_request_json 跳过带值选项的参数位，避免参数值恰为 "--json" 时误触发 JSON 渲染。
        for not_json in [
            vec![
                "lattice",
                "session",
                "send",
                "hi",
                "--session",
                "abcd",
                "--channel",
                "--json",
            ],
            vec![
                "lattice",
                "session",
                "context-op",
                "abcd",
                "--replace-step",
                "2",
                "--json",
            ],
            vec![
                "lattice",
                "session",
                "context-op",
                "abcd",
                "--replace-image",
                "2",
                "@a.png",
                "--json",
            ],
            vec!["lattice", "session", "feed", "abcd", "--image", "--json"],
        ] {
            let os: Vec<std::ffi::OsString> = not_json.iter().map(Into::into).collect();
            assert!(
                !super::args_request_json(&os),
                "选项值位置上的 --json 不应误触发 JSON 模式：{not_json:?}"
            );
        }
        for is_json in [
            vec![
                "lattice",
                "session",
                "context-op",
                "abcd",
                "--replace-step",
                "2",
                "ok",
                "--json",
            ],
            vec![
                "lattice",
                "session",
                "context-op",
                "abcd",
                "--replace-image",
                "2",
                "@a.png",
                "ok",
                "-j",
            ],
        ] {
            let os: Vec<std::ffi::OsString> = is_json.iter().map(Into::into).collect();
            assert!(
                super::args_request_json(&os),
                "真实 --json / -j 标志应正确触发 JSON 模式：{is_json:?}"
            );
        }
    }
}

#[cfg(test)]
mod store_upgrade_cli_tests {
    use super::*;

    #[test]
    fn upgrade_store_options_and_help() {
        for args in [
            vec!["daemon", "restart"],
            vec!["daemon", "restart", "--upgrade-store"],
            vec!["daemon", "install"],
            vec!["daemon", "install", "--upgrade-store"],
            vec![
                "daemon",
                "install",
                "--drain-timeout",
                "30s",
                "--upgrade-store",
            ],
        ] {
            let cli = parse_cli(std::iter::once("lattice").chain(args.clone()))
                .unwrap_or_else(|_| panic!("参数应被接受：{args:?}"));
            let upgrade_store = match cli.command {
                Some(Commands::Daemon {
                    action: commands::daemon::DaemonAction::Restart(parsed),
                }) => parsed.upgrade_store,
                Some(Commands::Daemon {
                    action: commands::daemon::DaemonAction::Install(parsed),
                }) => {
                    let seconds = if args.contains(&"30s") { 30 } else { 60 };
                    assert_eq!(
                        parsed.drain_timeout.as_duration(),
                        std::time::Duration::from_secs(seconds)
                    );
                    parsed.upgrade_store
                }
                _ => panic!("应解析为重启或安装命令"),
            };
            assert_eq!(
                upgrade_store,
                args.contains(&"--upgrade-store"),
                "升级标志解析不符：{args:?}"
            );
        }
        for sub in ["restart", "install", "start"] {
            let mut command = cli_command();
            let help = command
                .find_subcommand_mut("daemon")
                .unwrap()
                .find_subcommand_mut(sub)
                .unwrap()
                .render_help()
                .to_string();
            assert_eq!(
                help.contains("--upgrade-store"),
                sub != "start",
                "升级选项归属错误：{sub}"
            );
            if sub != "start" {
                assert!(
                    help.contains("发现旧版会话库或 IM 台账时直接升级，跳过终端确认"),
                    "缺少升级说明：{sub}"
                );
            }
            assert!(!help.contains("-j, --json"), "不支持 JSON 的命令应隐藏选项");
        }
    }

    #[test]
    fn upgrade_store_argument_errors() {
        for (args, json, command, reason) in [
            (
                vec!["lattice", "daemon", "restart", "--upgrade-store", "--json"],
                true,
                "restart",
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "--json", "daemon", "restart", "--upgrade-store"],
                true,
                "restart",
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "daemon", "install", "--upgrade-store", "--json"],
                true,
                "install",
                "不支持 `--json`",
            ),
            (
                vec!["lattice", "daemon", "start", "--upgrade-store"],
                false,
                "start",
                "未知参数",
            ),
            (
                vec!["lattice", "daemon", "start", "--upgrade-store", "--json"],
                true,
                "start",
                "未知参数",
            ),
        ] {
            let raw: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            let error = parse_cli(raw.clone()).err().expect("应拒绝非法参数");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                render_cli_parse_error(&raw, &error, &mut out, &mut err),
                Some(2)
            );
            let message = if json {
                assert!(err.is_empty(), "JSON 错误不应写 stderr");
                let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(value["kind"], "bad_request");
                value["message"].as_str().unwrap().to_owned()
            } else {
                assert!(out.is_empty(), "文本错误不应写 stdout");
                String::from_utf8(err).unwrap()
            };
            assert!(message.contains(reason), "错误原因不符：{message}");
            assert!(
                message.contains(&format!("lattice daemon {command} --help")),
                "帮助指引不符：{message}"
            );
        }
    }

    #[test]
    fn im_reload_upgrade_ledger_parsing_help_and_json_conflict() {
        for (args, expected_flag) in [
            (vec!["im", "reload"], false),
            (vec!["im", "reload", "--upgrade-ledger"], true),
            (vec!["--json", "im", "reload"], false),
            (vec!["im", "reload", "--json"], false),
        ] {
            let cli = parse_cli(std::iter::once("lattice").chain(args.clone()))
                .unwrap_or_else(|_| panic!("参数应被接受：{args:?}"));
            match cli.command {
                Some(Commands::Im {
                    action: commands::im::ImAction::Reload(parsed),
                }) => assert_eq!(parsed.upgrade_ledger, expected_flag),
                _ => panic!("应解析为 im reload 命令"),
            }
        }

        let mut command = cli_command();
        let help = command
            .find_subcommand_mut("im")
            .unwrap()
            .find_subcommand_mut("reload")
            .unwrap()
            .render_help()
            .to_string();
        assert!(help.contains("--upgrade-ledger"));
        assert!(help.contains("重载前升级旧版 IM 台账"));
        assert!(help.contains("以 JSON 输出结果，不能与 --upgrade-ledger 同时使用"));

        for args in [
            vec!["lattice", "--json", "im", "reload", "--upgrade-ledger"],
            vec!["lattice", "im", "reload", "--upgrade-ledger", "--json"],
            vec!["lattice", "-j", "im", "reload", "--upgrade-ledger"],
        ] {
            let raw: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            let error = parse_cli(raw.clone()).err().expect("应拒绝与 --json 混用");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(
                render_cli_parse_error(&raw, &error, &mut out, &mut err),
                Some(2)
            );
            assert!(err.is_empty(), "JSON 冲突错误应输出到 stdout 而非 stderr");
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(value["type"], "error");
            assert_eq!(value["kind"], "bad_request");
            assert_eq!(
                value["message"],
                "`--upgrade-ledger` 不能与 `--json` 同时使用；执行 `lattice im reload --help` 查看用法"
            );
        }
    }
}
