// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 快速二进制黑盒测试：CLI 帮助表面与 `HOME` 隔离。

use lattice_system_harness::{
    FAKE_API_KEY, LatticeCommand, LatticeDaemonDriver, LatticeDriver, ScenarioSpec, ScenarioWorld,
    assert_exit_code, assert_exit_success, assert_no_secret, assert_stderr_contains,
    assert_stdout_contains_all, finalize_with_failure_artifacts,
};

fn driver() -> LatticeDriver {
    LatticeDriver::from_env().expect("LATTICE_BIN 必须指向已构建的 lattice 二进制")
}

fn daemon_driver() -> LatticeDaemonDriver {
    LatticeDaemonDriver::from_env()
        .expect("LATTICE_DAEMON_BIN 必须指向已构建的 lattice-daemon 二进制")
}

/// `lattice --help` 必须列出的公开子命令。
const EXPECTED_PUBLIC_COMMANDS: &[&str] =
    &["run", "daemon", "im", "auth", "models", "session", "tui"];
const REMOVED_PUBLIC_COMMANDS: &[&str] = &["audit", "lancet"];

fn validate_version_output(stdout: &[u8], program: &str, daemon: bool) -> Result<(), String> {
    let text = std::str::from_utf8(stdout).map_err(|e| format!("版本输出不是 UTF-8：{e}"))?;
    let body = text
        .strip_prefix(&format!("{program} alpha-"))
        .and_then(|body| body.strip_suffix("）\n"))
        .ok_or_else(|| format!("版本输出前缀或结尾不符：{text}"))?;
    let (date, fields) = body.split_once("（构建 ").ok_or("版本输出缺少构建身份")?;
    if date != "未知"
        && !(date.len() == 10
            && date.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 4 | 7) {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            }))
    {
        return Err(format!("提交日期格式不符：{date}"));
    }
    let (identity, protocol) = fields
        .split_once("，IPC 协议 ")
        .ok_or("版本输出缺少 IPC 协议号")?;
    if identity != "未知" {
        let commit = identity.strip_suffix("+dirty").unwrap_or(identity);
        if commit.len() != 12
            || !commit
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(format!("构建身份格式不符：{identity}"));
        }
    }
    let protocol = if daemon {
        let (protocol, format) = protocol
            .split_once("，会话库格式 ")
            .ok_or("后台版本缺少会话库格式")?;
        if !format.bytes().all(|b| b.is_ascii_digit()) || format.parse::<u32>().is_err() {
            return Err(format!("会话库格式号不是 u32：{format}"));
        }
        protocol
    } else {
        protocol
    };
    if !protocol.bytes().all(|b| b.is_ascii_digit()) || protocol.parse::<u8>().is_err() {
        return Err(format!("IPC 协议号不是 u8：{protocol}"));
    }
    Ok(())
}

#[test]
fn fast_version_flags_report_build_identity_and_supported_formats() {
    let spec = ScenarioSpec::fast("lattice-version");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let cli = driver();
    let daemon = daemon_driver();
    let mut evidence =
        lattice_system_harness::ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new())
            .unwrap();
    let result = (|| -> Result<(), String> {
        for (program, is_daemon) in [("lattice", false), ("lattice-daemon", true)] {
            let mut long_output = None;
            for flag in ["--version", "-V"] {
                let command = LatticeCommand {
                    args: vec![flag.into()],
                    timeout: Some(spec.step_timeout()),
                };
                let output = if is_daemon {
                    daemon.run(&world, &command)
                } else {
                    cli.run(&world, &command)
                }
                .map_err(|e| e.to_string())?;
                evidence.record_command(format!("查询 {program} {flag}"), &output);
                assert_exit_code(&output, 0).map_err(|e| e.to_string())?;
                if !output.stderr.is_empty() {
                    return Err(format!("{program} {flag} 不应写标准错误"));
                }
                validate_version_output(&output.stdout, program, is_daemon)?;
                if let Some(long) = &long_output {
                    if long != &output.stdout {
                        return Err(format!("{program} 的 --version 与 -V 输出应逐字节一致"));
                    }
                } else {
                    long_output = Some(output.stdout);
                }
            }
        }
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn models_help_advertises_refresh_and_rejects_list_filters_on_refresh() {
    let spec = ScenarioSpec::fast("models-refresh-help");
    let world = ScenarioWorld::new(&spec.name).unwrap();
    let driver = driver();
    let mut evidence =
        lattice_system_harness::ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new())
            .unwrap();
    let result = (|| {
        for args in [
            vec!["models", "--help"],
            vec!["models", "refresh", "--help"],
        ] {
            let output = driver
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.iter().map(|arg| (*arg).into()).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .unwrap();
            evidence.record_command("查询 models 帮助", &output);
            assert_exit_code(&output, 0).map_err(|error| error.to_string())?;
            assert_stdout_contains_all(&output, &["refresh"]).map_err(|error| error.to_string())?;
        }
        let output = driver
            .run(
                &world,
                &LatticeCommand {
                    args: vec!["--json", "models", "--auth", "refresh"]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    timeout: Some(spec.step_timeout()),
                },
            )
            .unwrap();
        evidence.record_command("拒绝带过滤参数的 models refresh", &output);
        assert_exit_code(&output, 2).map_err(|error| error.to_string())?;
        let error: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
        if error["kind"] != "bad_request" {
            return Err("带过滤参数的 refresh 必须返回参数用法错误".into());
        }
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_home_xdg_isolated_from_developer_home() {
    let world = ScenarioWorld::new("lattice-harness-home").expect("创建场景世界失败");
    world
        .real_home_leak_check()
        .expect("场景不得复用开发者的真实 HOME");
    assert!(world.home().starts_with(world.root()));
    assert!(world.session_store_dir().starts_with(world.home()));
    // 操作系统分配的临时端口（非零代表系统已预留）。
    assert!(world.port() != 0, "场景必须持有操作系统分配的端口");
}

#[test]
fn fast_cli_help_lists_public_commands() {
    let spec = ScenarioSpec::load_fixture("cli_help_surface.json").expect("加载场景夹具失败");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let driver = driver();
    let output = driver.help(&world, &spec).expect("执行 --help 失败");

    // 将退出码检查与公开子命令语义检查合并进同一个 `Result`，使语义断言失败同样落盘失败产物——
    // 避免只在进程非零退出时保留产物而在子命令缺失时裸 panic。
    let result = assert_exit_success(&output)
        .and_then(|_| assert_stdout_contains_all(&output, EXPECTED_PUBLIC_COMMANDS))
        .and_then(|_| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for removed in REMOVED_PUBLIC_COMMANDS {
                if stdout.split_whitespace().any(|token| token == *removed) {
                    return Err(lattice_system_harness::AssertError::StdoutMissing {
                        expected: format!("已移除的子命令 `{removed}` 不得再出现在 --help 中"),
                    });
                }
            }
            Ok(())
        });
    finalize_with_failure_artifacts(&world, &spec.name, "lattice --help", &output, &[], result)
        .unwrap_or_else(|report| panic!("--help 应以退出码 0 列出全部公开子命令\n{report}"));

    let daemon_help = driver
        .run(
            &world,
            &LatticeCommand {
                args: vec!["daemon".into(), "--help".into()],
                timeout: Some(spec.step_timeout()),
            },
        )
        .unwrap();
    let daemon_help_result = assert_exit_code(&daemon_help, 0)
        .and_then(|_| assert_stdout_contains_all(&daemon_help, &["status", "stop", "install"]))
        .and_then(|_| {
            let stdout = String::from_utf8_lossy(&daemon_help.stdout);
            if stdout.split_whitespace().any(|token| token == "serve") {
                return Err(lattice_system_harness::AssertError::StdoutMissing {
                    expected: "已移除的 `daemon serve` 不得再出现在 `lattice daemon --help` 中"
                        .into(),
                });
            }
            Ok(())
        });
    finalize_with_failure_artifacts(
        &world,
        &spec.name,
        "lattice daemon --help",
        &daemon_help,
        &[],
        daemon_help_result,
    )
    .unwrap_or_else(|report| panic!("lattice daemon --help 不符合预期\n{report}"));

    let im_help = driver
        .run(
            &world,
            &LatticeCommand {
                args: vec!["im".into(), "--help".into()],
                timeout: Some(spec.step_timeout()),
            },
        )
        .unwrap();
    let im_help_result = assert_exit_code(&im_help, 0)
        .and_then(|_| assert_stdout_contains_all(&im_help, &["auth", "reload"]));
    finalize_with_failure_artifacts(
        &world,
        &spec.name,
        "lattice im --help",
        &im_help,
        &[],
        im_help_result,
    )
    .unwrap_or_else(|report| panic!("lattice im --help 不符合预期\n{report}"));

    for (args, expected) in [
        (
            vec!["session", "--help"],
            vec!["usage", "feed", "context-op", "trigger", "inspect"],
        ),
        (
            vec!["run", "--help"],
            vec![
                "--image",
                "<路径>",
                "--channel",
                "<渠道>",
                "--expected-position",
                "<节点号>",
                "--model",
                "--effort",
                "<provider>/<model>",
                "--nodes <名单>",
                "省略时继承",
                "off/minimal/low/medium/high/xhigh/max",
            ],
        ),
        (
            vec!["session", "send", "--help"],
            vec![
                "--image",
                "<路径>",
                "--channel",
                "<渠道>",
                "--expected-position",
                "<节点号>",
                "--model",
                "--effort",
                "<provider>/<model>",
                "--nodes <名单>",
                "省略时继承",
                "off/minimal/low/medium/high/xhigh/max",
            ],
        ),
        (
            vec!["session", "feed", "--help"],
            vec![
                "<会话ID>",
                "--image",
                "<路径>",
                "--channel",
                "<渠道>",
                "--expected-position",
                "<节点号>",
            ],
        ),
        (
            vec!["session", "context-op", "--help"],
            vec![
                "<会话ID>",
                "--omit-node",
                "--replace-input",
                "--image",
                "--replace-step",
                "--omit-invocation",
                "--replace-tool-result",
                "--strip-reasoning",
                "--omit-image",
                "--replace-image",
                "--channel",
                "<渠道>",
                "--expected-position",
                "<节点号>",
            ],
        ),
        (
            vec!["session", "trigger", "--help"],
            vec![
                "<会话ID>",
                "--channel",
                "<渠道>",
                "--expected-position",
                "<节点号>",
                "--agent",
                "--model",
                "--effort",
            ],
        ),
        (
            vec!["session", "inspect", "--help"],
            vec!["<会话ID>", "--position", "<节点号>"],
        ),
        (
            vec!["session", "usage", "--help"],
            vec!["<会话ID>", "等量 API 费用", "未知项显示 -", "--json"],
        ),
        (
            vec!["tui", "--help"],
            vec![
                "打开终端交互界面",
                "用法：lattice tui [选项] [会话ID]",
                "--agent <Agent>",
                "--nodes <名单>",
            ],
        ),
    ] {
        let output = driver
            .run(
                &world,
                &LatticeCommand {
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    timeout: Some(spec.step_timeout()),
                },
            )
            .unwrap();
        let result = assert_exit_code(&output, 0)
            .and_then(|_| assert_stdout_contains_all(&output, &expected))
            .and_then(|_| {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for forbidden in [
                    "Usage:",
                    "Commands:",
                    "Arguments:",
                    "Options:",
                    "Print help",
                    "[default:",
                    "[possible values:",
                ] {
                    if stdout.contains(forbidden) {
                        return Err(lattice_system_harness::AssertError::StdoutMissing {
                            expected: format!("帮助输出不应残留英文 `{forbidden}`"),
                        });
                    }
                }
                if args.first() == Some(&"tui") && stdout.contains("-j, --json") {
                    return Err(lattice_system_harness::AssertError::StdoutMissing {
                        expected: "`lattice tui --help` 不应暴露 `-j, --json`".into(),
                    });
                }
                Ok(())
            });
        finalize_with_failure_artifacts(&world, &spec.name, &args.join(" "), &output, &[], result)
            .unwrap_or_else(|report| panic!("帮助输出不符合预期\n{report}"));
    }
    for args in [vec!["session", "usage"], vec!["session", "usage", "--json"]] {
        let output = driver
            .run(
                &world,
                &LatticeCommand {
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    timeout: Some(spec.step_timeout()),
                },
            )
            .unwrap();
        let result = assert_exit_code(&output, 2).and_then(|_| {
            if args.contains(&"--json") {
                assert_stdout_contains_all(
                    &output,
                    &["\"type\":\"error\"", "\"kind\":\"bad_request\""],
                )
            } else {
                assert_stderr_contains(&output, "<会话ID>")
            }
        });
        finalize_with_failure_artifacts(&world, &spec.name, &args.join(" "), &output, &[], result)
            .unwrap_or_else(|report| panic!("session usage 缺少会话标识时应报错退出\n{report}"));
    }
    for command in [vec!["run"], vec!["session", "send"]] {
        for json in [false, true] {
            for (flag, value, expected_err) in [
                ("--model", "invalid", "模型引用"),
                ("--effort", "none", "推理档位"),
            ] {
                let mut args = Vec::new();
                if json {
                    args.push("--json");
                }
                args.extend(command.clone());
                args.extend(["hello", "--agent", "reader", flag, value]);
                let output = driver
                    .run(
                        &world,
                        &LatticeCommand {
                            args: args.iter().map(|arg| (*arg).into()).collect(),
                            timeout: Some(spec.step_timeout()),
                        },
                    )
                    .unwrap();
                let result = assert_exit_code(&output, 2).and_then(|_| {
                    if json {
                        assert_stdout_contains_all(
                            &output,
                            &[
                                "\"type\":\"error\"",
                                "\"kind\":\"bad_request\"",
                                expected_err,
                            ],
                        )
                    } else {
                        assert_stderr_contains(&output, expected_err)
                    }
                });
                finalize_with_failure_artifacts(
                    &world,
                    &spec.name,
                    &args.join(" "),
                    &output,
                    &[],
                    result,
                )
                .unwrap();
            }
        }
    }
    for args in [
        vec!["tui", "--agent", "reader", "--json"],
        vec!["--json", "tui", "--agent", "reader"],
        vec!["-j", "tui", "abcd"],
    ] {
        let output = driver
            .run(
                &world,
                &LatticeCommand {
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    timeout: Some(spec.step_timeout()),
                },
            )
            .unwrap();
        let result = assert_exit_code(&output, 2).and_then(|_| {
            assert_stdout_contains_all(
                &output,
                &[
                    "\"type\":\"error\"",
                    "\"kind\":\"bad_request\"",
                    "`lattice tui` 不支持 `--json`",
                ],
            )
        });
        finalize_with_failure_artifacts(&world, &spec.name, &args.join(" "), &output, &[], result)
            .unwrap_or_else(|report| panic!("tui --json 应显式拒绝并退出 2\n{report}"));
    }
}

#[test]
fn fast_context_domain_cli_validation() {
    let spec = ScenarioSpec::fast("context-domain-cli-validation");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let driver = driver();
    let sid = "0123456789abcdef0123456789abcdef";

    // 参数组合与本地预检均在连接后台前以退出码 2 拒绝。
    let cases: &[(&str, Vec<&str>, &str)] = &[
        (
            "run 无 --session 时拒绝 --expected-position",
            vec!["run", "hi", "--agent", "reader", "--expected-position", "0"],
            "--session",
        ),
        (
            "session send 无 --session 时拒绝 --expected-position",
            vec![
                "session",
                "send",
                "hi",
                "--agent",
                "reader",
                "--expected-position",
                "0",
            ],
            "--session",
        ),
        (
            "session send 拒绝首尾含空白的非法通道名",
            vec![
                "session",
                "send",
                "hi",
                "--agent",
                "reader",
                "--channel",
                " bad",
            ],
            "来源渠道",
        ),
        (
            "session send 拒绝空通道名",
            vec![
                "session",
                "send",
                "hi",
                "--agent",
                "reader",
                "--channel",
                "",
            ],
            "来源渠道",
        ),
        (
            "session feed 缺少正文与图片",
            vec!["session", "feed", sid],
            "<消息>",
        ),
        (
            "session context-op 缺少任何编辑项",
            vec!["session", "context-op", sid],
            "至少需要指定一条上下文编辑操作",
        ),
        (
            "session context-op --image 未跟在 --replace-input 之后",
            vec!["session", "context-op", sid, "--image", "a.png"],
            "--image 只能紧跟在 --replace-input 之后",
        ),
        (
            "session context-op --image 紧跟在 --omit-node 之后",
            vec![
                "session",
                "context-op",
                sid,
                "--omit-node",
                "1",
                "--image",
                "a.png",
            ],
            "--image 只能紧跟在 --replace-input 之后",
        ),
        (
            "session inspect --position 拒绝前导加号",
            vec!["session", "inspect", sid, "--position", "+1"],
            "节点号",
        ),
        (
            "session trigger --expected-position 拒绝前导加号",
            vec!["session", "trigger", sid, "--expected-position", "+1"],
            "节点号",
        ),
    ];

    for (label, raw_args, expected_stderr) in cases {
        for json in [false, true] {
            let mut args = Vec::new();
            if json {
                args.push("--json");
            }
            args.extend_from_slice(raw_args);
            let output = driver
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.iter().map(|arg| (*arg).into()).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .expect("执行参数校验命令失败");
            let result = assert_exit_code(&output, 2).and_then(|_| {
                if json {
                    assert_stdout_contains_all(
                        &output,
                        &["\"type\":\"error\"", "\"kind\":\"bad_request\""],
                    )
                } else {
                    assert_stderr_contains(&output, expected_stderr)
                }
            });
            finalize_with_failure_artifacts(
                &world,
                &spec.name,
                &format!("{label} (json={json})"),
                &output,
                &[],
                result,
            )
            .unwrap_or_else(|report| panic!("{label} (json={json}) 校验失败\n{report}"));
        }
    }
}

#[test]
fn fast_bare_lattice_prints_help_and_exits_zero() {
    let spec = ScenarioSpec::fast("lattice-harness-bare");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let output = driver()
        .bare_invoke(&world, &spec)
        .expect("裸调用 lattice 失败");

    let result = assert_exit_success(&output)
        .and_then(|_| assert_stdout_contains_all(&output, &["session"]));
    finalize_with_failure_artifacts(&world, &spec.name, "lattice", &output, &[], result)
        .unwrap_or_else(|report| panic!("裸调用 lattice 应以退出码 0 提及 session\n{report}"));
}

#[test]
fn fast_unknown_command_rejected() {
    let spec = ScenarioSpec::fast("lattice-harness-unknown");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let output = driver()
        .run(
            &world,
            &LatticeCommand {
                args: vec!["not-a-real-command".into()],
                timeout: Some(spec.step_timeout()),
            },
        )
        .expect("执行未知子命令失败");

    let result =
        assert_exit_code(&output, 2).and_then(|_| assert_stderr_contains(&output, "未知子命令"));
    finalize_with_failure_artifacts(
        &world,
        &spec.name,
        "lattice not-a-real-command",
        &output,
        &[],
        result,
    )
    .unwrap_or_else(|report| panic!("未知子命令应以退出码 2 报告未知子命令\n{report}"));
}

#[test]
fn fast_lattice_daemon_chinese_help_and_argument_validation() {
    let spec = ScenarioSpec::fast("lattice-daemon-cli-args");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let daemon = daemon_driver();
    let mut evidence =
        lattice_system_harness::ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new())
            .unwrap();
    let abs_root = world
        .session_store_dir()
        .parent()
        .expect("场景状态根")
        .display()
        .to_string();

    let result = (|| -> Result<(), String> {
        for flag in ["--help", "-h"] {
            let output = daemon
                .run(
                    &world,
                    &LatticeCommand {
                        args: vec![flag.into()],
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("查询 lattice-daemon 帮助（{flag}）"), &output);
            assert_exit_code(&output, 0).map_err(|e| e.to_string())?;
            assert_stdout_contains_all(
                &output,
                &[
                    "运行 LATTICE 本地后台守护进程",
                    "用法：lattice-daemon --state-root <绝对路径> [--drain-timeout <时长>]",
                    "选项：",
                    "--state-root <绝对路径>",
                    "--drain-timeout <时长>",
                    "-h, --help",
                    "显示帮助",
                    "-V, --version",
                    "显示版本信息",
                ],
            )
            .map_err(|e| e.to_string())?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            for forbidden in ["Usage:", "Options:", "[default:", "Print version"] {
                if stdout.contains(forbidden) {
                    return Err(format!("中文帮助输出不应包含 `{forbidden}`：{stdout}"));
                }
            }
        }

        let invalid_cases: Vec<(&str, Vec<String>, &str)> = vec![
            ("缺 --state-root（裸调用）", vec![], "--state-root"),
            (
                "缺 --state-root（仅带 --drain-timeout）",
                vec!["--drain-timeout".into(), "30s".into()],
                "--state-root",
            ),
            (
                "相对路径 --state-root",
                vec!["--state-root".into(), "relative/state".into()],
                "绝对路径",
            ),
            (
                "当前目录相对路径 --state-root",
                vec!["--state-root".into(), "./state".into()],
                "绝对路径",
            ),
            (
                "非法 --drain-timeout 单位 1h",
                vec![
                    "--state-root".into(),
                    abs_root.clone(),
                    "--drain-timeout".into(),
                    "1h".into(),
                ],
                "排空时长",
            ),
            (
                "负数 --drain-timeout -1",
                vec![
                    "--state-root".into(),
                    abs_root.clone(),
                    "--drain-timeout".into(),
                    "-1".into(),
                ],
                "排空时长",
            ),
            (
                "小数 --drain-timeout 1.5s",
                vec![
                    "--state-root".into(),
                    abs_root,
                    "--drain-timeout".into(),
                    "1.5s".into(),
                ],
                "排空时长",
            ),
        ];

        for (label, args, expected_stderr) in invalid_cases {
            let output = daemon
                .run(
                    &world,
                    &LatticeCommand {
                        args,
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("校验参数错误（{label}）"), &output);
            assert_exit_code(&output, 2).map_err(|e| format!("{label}: {e}"))?;
            assert_stderr_contains(&output, expected_stderr)
                .map_err(|e| format!("{label}: {e}"))?;
        }
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_lattice_daemon_group_chinese_help_and_argument_validation() {
    let spec = ScenarioSpec::fast("lattice-daemon-subcommands-help");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let cli = driver();
    let mut evidence =
        lattice_system_harness::ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new())
            .unwrap();

    let result = (|| -> Result<(), String> {
        // 顶层 `lattice --help` 中的 `daemon` 条目统一为中文摘要。
        let top_help = cli.help(&world, &spec).map_err(|e| e.to_string())?;
        evidence.record_command("查询顶层 lattice --help", &top_help);
        assert_exit_code(&top_help, 0).map_err(|e| e.to_string())?;
        assert_stdout_contains_all(&top_help, &["管理本地后台守护进程"])
            .map_err(|e| e.to_string())?;

        let forbidden_english = [
            "Usage:",
            "Commands:",
            "Options:",
            "Print help",
            "Verbose logging",
            "Emit JSONL",
            "[default:",
            "Manage the local daemon",
            "Query the running daemon",
            "Stop accepting new work",
        ];

        for flag in ["--help", "-h"] {
            let group_out = cli
                .run(
                    &world,
                    &LatticeCommand {
                        args: vec!["daemon".into(), flag.into()],
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("查询 lattice daemon 帮助（{flag}）"), &group_out);
            assert_exit_code(&group_out, 0).map_err(|e| e.to_string())?;
            assert_stdout_contains_all(
                &group_out,
                &[
                    "管理本地后台守护进程",
                    "用法：lattice daemon [选项] <命令>",
                    "命令：",
                    "status",
                    "start",
                    "restart",
                    "stop",
                    "install",
                    "选项：",
                    "-h, --help",
                    "显示帮助",
                ],
            )
            .map_err(|e| e.to_string())?;
            let group_stdout = String::from_utf8_lossy(&group_out.stdout);
            for forbidden in forbidden_english {
                if group_stdout.contains(forbidden) {
                    return Err(format!(
                        "`lattice daemon {flag}` 不应残留英文 `{forbidden}`：{group_stdout}"
                    ));
                }
            }

            for (sub, expected_snippets) in [
                (
                    "status",
                    &[
                        "查看运行中的后台状态",
                        "用法：lattice daemon status [选项]",
                        "选项：",
                        "--json",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    "start",
                    &[
                        "启动已安装的用户级 systemd 服务",
                        "用法：lattice daemon start [选项]",
                        "选项：",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    "restart",
                    &[
                        "重启已安装的用户级 systemd 服务",
                        "用法：lattice daemon restart [选项]",
                        "--upgrade-store",
                        "发现旧版会话库或 IM 台账时直接升级，跳过终端确认",
                        "选项：",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    "stop",
                    &[
                        "停止后台并等待在途工作收尾",
                        "用法：lattice daemon stop [选项]",
                        "选项：",
                        "--json",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    "install",
                    &[
                        "安装并启动用户级 systemd 服务",
                        "用法：lattice daemon install [选项]",
                        "--upgrade-store",
                        "发现旧版会话库或 IM 台账时直接升级，跳过终端确认",
                        "选项：",
                        "--drain-timeout <时长>",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
            ] {
                let sub_out = cli
                    .run(
                        &world,
                        &LatticeCommand {
                            args: vec!["daemon".into(), sub.into(), flag.into()],
                            timeout: Some(spec.step_timeout()),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                evidence.record_command(
                    format!("查询 lattice daemon {sub} 帮助（{flag}）"),
                    &sub_out,
                );
                assert_exit_code(&sub_out, 0).map_err(|e| format!("{sub} {flag}: {e}"))?;
                assert_stdout_contains_all(&sub_out, expected_snippets)
                    .map_err(|e| format!("{sub} {flag}: {e}"))?;
                let sub_stdout = String::from_utf8_lossy(&sub_out.stdout);
                if sub == "start" && sub_stdout.contains("--upgrade-store") {
                    return Err("start 帮助不应包含升级选项".into());
                }
                for forbidden in forbidden_english {
                    if sub_stdout.contains(forbidden) {
                        return Err(format!(
                            "`lattice daemon {sub} {flag}` 不应残留英文 `{forbidden}`：{sub_stdout}"
                        ));
                    }
                }
                if matches!(sub, "install" | "start" | "restart")
                    && (sub_stdout.contains("-j, --json")
                        || sub_stdout.contains("以 JSON 输出结果"))
                {
                    return Err(format!(
                        "`lattice daemon {sub} {flag}` 选项表不应把 `--json` 列为可用选项：{sub_stdout}"
                    ));
                }
            }
        }

        for (label, args, expected_stderr) in [
            ("缺少子命令", vec!["daemon"], "缺少子命令"),
            (
                "start 拒绝升级选项",
                vec!["daemon", "start", "--upgrade-store"],
                "未知参数；执行 `lattice daemon start --help` 查看用法",
            ),
            (
                "已移除的 serve 子命令",
                vec!["daemon", "serve"],
                "未知子命令",
            ),
            (
                "install 非法排空单位",
                vec!["daemon", "install", "--drain-timeout", "1h"],
                "排空时长",
            ),
            (
                "install 未知参数",
                vec!["daemon", "install", "--unknown"],
                "未知参数",
            ),
        ] {
            let out = cli
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.into_iter().map(String::from).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("校验 daemon 参数错误（{label}）"), &out);
            assert_exit_code(&out, 2).map_err(|e| format!("{label}: {e}"))?;
            assert_stderr_contains(&out, expected_stderr).map_err(|e| format!("{label}: {e}"))?;
        }

        // JSON 模式下 `lattice daemon` 组的参数错误与 `install --json` 均保持既有 JSON 错误形状、输出中文且保持脱敏。
        for (label, args, expected_msg) in [
            ("JSON 缺少子命令", vec!["--json", "daemon"], "缺少子命令"),
            (
                "restart 升级拒绝 JSON",
                vec!["daemon", "restart", "--upgrade-store", "--json"],
                "不支持 `--json`",
            ),
            (
                "install 升级拒绝 JSON",
                vec!["daemon", "install", "--upgrade-store", "--json"],
                "不支持 `--json`",
            ),
            (
                "JSON 未知子命令",
                vec!["--json", "daemon", "serve"],
                "未知子命令",
            ),
            (
                "JSON status 未知参数",
                vec!["--json", "daemon", "status", "--bad"],
                "未知参数",
            ),
            (
                "JSON install 非法排空单位",
                vec!["--json", "daemon", "install", "--drain-timeout", "1h"],
                "排空时长",
            ),
            (
                "install 后置 --json",
                vec!["daemon", "install", "--json"],
                "不支持 `--json`",
            ),
            (
                "install 前置 --json",
                vec!["--json", "daemon", "install"],
                "不支持 `--json`",
            ),
            (
                "install 短标志 -j",
                vec!["-j", "daemon", "install"],
                "不支持 `--json`",
            ),
            (
                "start 后置 --json",
                vec!["daemon", "start", "--json"],
                "不支持 `--json`",
            ),
            (
                "restart 前置 --json",
                vec!["--json", "daemon", "restart"],
                "不支持 `--json`",
            ),
            (
                "JSON 参数含秘密字面脱敏",
                vec!["--json", "daemon", "status", FAKE_API_KEY],
                "未知参数",
            ),
            (
                "JSON 排空时长含秘密字面脱敏",
                vec![
                    "--json",
                    "daemon",
                    "install",
                    "--drain-timeout",
                    FAKE_API_KEY,
                ],
                "排空时长",
            ),
        ] {
            let out = cli
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.into_iter().map(String::from).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("校验 daemon JSON 参数错误（{label}）"), &out);
            assert_exit_code(&out, 2).map_err(|e| format!("{label}: {e}"))?;
            assert_no_secret(&out, FAKE_API_KEY).map_err(|e| format!("{label}: {e}"))?;
            if !out.stderr.is_empty() {
                return Err(format!(
                    "{label}: JSON 模式参数错误不应写标准错误：{}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("{label}: 标准输出不是合法 JSON（{e}）：{stdout}"))?;
            let obj = parsed
                .as_object()
                .ok_or_else(|| format!("{label}: 应输出 JSON 对象：{parsed}"))?;
            if obj.len() != 3 {
                return Err(format!(
                    "{label}: JSON 错误字段数应保持 3 项（type/kind/message），实际：{parsed}"
                ));
            }
            if parsed.get("type").and_then(serde_json::Value::as_str) != Some("error")
                || parsed.get("kind").and_then(serde_json::Value::as_str) != Some("bad_request")
            {
                return Err(format!("{label}: JSON 错误 type/kind 不符：{parsed}"));
            }
            let msg = parsed
                .get("message")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("{label}: message 字段缺失或非字符串：{parsed}"))?;
            if !msg.contains(expected_msg) || msg.contains("invalid command") {
                return Err(format!(
                    "{label}: 期望中文错误包含 `{expected_msg}` 且不含英文回退，实际：{msg}"
                ));
            }
        }

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_lattice_im_group_chinese_help_and_argument_validation() {
    let spec = ScenarioSpec::fast("lattice-im-chinese-help");
    let world = ScenarioWorld::new(&spec.name).unwrap();
    let cli = driver();
    let mut evidence = lattice_system_harness::ScenarioEvidence::new(
        &world,
        &spec.name,
        vec![FAKE_API_KEY.to_owned()],
    )
    .unwrap();

    let result = (|| -> Result<(), String> {
        let forbidden_english = [
            "Usage:",
            "Commands:",
            "Arguments:",
            "Options:",
            "Print help",
            "Verbose logging",
            "Emit JSONL",
            "[default:",
            "Manage built-in IM",
        ];

        for flag in ["--help", "-h"] {
            for (args, expected_snippets) in [
                (
                    vec!["im", flag],
                    &[
                        "管理内置 IM 网关与平台凭据",
                        "用法：lattice im [选项] <命令>",
                        "命令：",
                        "auth",
                        "reload",
                        "选项：",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    vec!["im", "auth", flag],
                    &[
                        "管理 IM 平台凭据",
                        "用法：lattice im auth [选项] <命令>",
                        "命令：",
                        "set",
                        "remove",
                        "status",
                        "选项：",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    vec!["im", "auth", "set", flag],
                    &[
                        "用法：lattice im auth set [选项] <平台>",
                        "参数：",
                        "<平台>",
                        "选项：",
                        "--json",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    vec!["im", "auth", "remove", flag],
                    &[
                        "用法：lattice im auth remove [选项] <平台>",
                        "参数：",
                        "<平台>",
                        "选项：",
                        "--json",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    vec!["im", "auth", "status", flag],
                    &[
                        "用法：lattice im auth status [选项]",
                        "选项：",
                        "--json",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
                (
                    vec!["im", "reload", flag],
                    &[
                        "用法：lattice im reload [选项]",
                        "选项：",
                        "--upgrade-ledger",
                        "重载前升级旧版 IM 台账",
                        "--json",
                        "以 JSON 输出结果，不能与 --upgrade-ledger 同时使用",
                        "-h, --help",
                        "显示帮助",
                    ][..],
                ),
            ] {
                let label = args.join(" ");
                let out = cli
                    .run(
                        &world,
                        &LatticeCommand {
                            args: args.into_iter().map(String::from).collect(),
                            timeout: Some(spec.step_timeout()),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                evidence.record_command(format!("查询 {label}"), &out);
                assert_exit_code(&out, 0).map_err(|e| format!("{label}: {e}"))?;
                assert_stdout_contains_all(&out, expected_snippets)
                    .map_err(|e| format!("{label}: {e}"))?;
                let stdout = String::from_utf8_lossy(&out.stdout);
                for forbidden in forbidden_english {
                    if stdout.contains(forbidden) {
                        return Err(format!(
                            "`lattice {label}` 不应残留英文 `{forbidden}`：{stdout}"
                        ));
                    }
                }
            }
        }

        for (label, args) in [
            ("im 缺少子命令", vec!["im"]),
            ("im auth 缺少子命令", vec!["im", "auth"]),
            ("im auth set 缺少平台", vec!["im", "auth", "set"]),
            (
                "im auth set 多余秘密参数",
                vec!["im", "auth", "set", "telegram", FAKE_API_KEY],
            ),
            ("im reload 未知参数", vec!["im", "reload", FAKE_API_KEY]),
        ] {
            let out = cli
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.into_iter().map(String::from).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("校验 im 文本参数错误（{label}）"), &out);
            assert_exit_code(&out, 2).map_err(|e| format!("{label}: {e}"))?;
            assert_no_secret(&out, FAKE_API_KEY).map_err(|e| format!("{label}: {e}"))?;
        }

        for (label, args) in [
            ("JSON im 缺少子命令", vec!["--json", "im"]),
            ("JSON im auth 缺少子命令", vec!["--json", "im", "auth"]),
            (
                "JSON im auth set 多余秘密参数",
                vec!["--json", "im", "auth", "set", "telegram", FAKE_API_KEY],
            ),
            (
                "JSON help im auth 含秘密参数",
                vec!["--json", "help", "im", "auth", FAKE_API_KEY],
            ),
        ] {
            let out = cli
                .run(
                    &world,
                    &LatticeCommand {
                        args: args.into_iter().map(String::from).collect(),
                        timeout: Some(spec.step_timeout()),
                    },
                )
                .map_err(|e| e.to_string())?;
            evidence.record_command(format!("校验 im JSON 参数错误（{label}）"), &out);
            assert_exit_code(&out, 2).map_err(|e| format!("{label}: {e}"))?;
            assert_no_secret(&out, FAKE_API_KEY).map_err(|e| format!("{label}: {e}"))?;
            if !out.stderr.is_empty() {
                return Err(format!(
                    "{label}: JSON 模式参数错误不应写标准错误：{}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("{label}: 非合法 JSON：{e}"))?;
            if parsed["type"] != "error" || parsed["kind"] != "bad_request" {
                return Err(format!("{label}: JSON 错误 type/kind 不符：{parsed}"));
            }
        }

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}
