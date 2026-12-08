// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! `lattice daemon install` 与 `lattice daemon` 人类可读输出场景验收测试。
//!
//! 所有用例均使用临时目录下的假 `systemctl` 脚本与隔离的 `XDG_CONFIG_HOME` / `HOME`，
//! 并将场景 `PATH` 仅指向假 `systemctl` 目录，绝不触碰宿主真实的 `systemctl` 或 `~/.config/systemd/user`。

use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use lattice_system_harness::{
    CommandOutcome, FAKE_API_KEY, FakeLlmServer, LatticeCommand, LatticeDaemonDriver,
    LatticeDriver, ProviderFixture, RunningCommand, ScenarioBudget, ScenarioEvidence, ScenarioSpec,
    ScenarioWorld, SessionSendDriver, SseScript, assert_exit_code, assert_stderr_contains,
    assert_stdout_contains_all,
};

mod support;

fn assert_stdout_has_line(outcome: &CommandOutcome, expected: &str) -> Result<(), String> {
    if String::from_utf8_lossy(&outcome.stdout)
        .lines()
        .any(|line| line == expected)
    {
        Ok(())
    } else {
        Err(format!("stdout 缺少完整行：{expected:?}"))
    }
}

fn assert_stdout_lacks_line(outcome: &CommandOutcome, unexpected: &str) -> Result<(), String> {
    if String::from_utf8_lossy(&outcome.stdout)
        .lines()
        .any(|line| line == unexpected)
    {
        Err(format!("stdout 不应包含完整行：{unexpected:?}"))
    } else {
        Ok(())
    }
}

fn assert_stderr_has_line(outcome: &CommandOutcome, expected: &str) -> Result<(), String> {
    if String::from_utf8_lossy(&outcome.stderr)
        .lines()
        .any(|line| line == expected)
    {
        Ok(())
    } else {
        Err(format!("stderr 缺少完整行：{expected:?}"))
    }
}

const FAKE_SYSTEMCTL_SCRIPT: &str = r#"#!/bin/sh
first=1
line=""
for arg in "$@"; do
    if [ "$first" -eq 1 ]; then
        line="$arg"
        first=0
    else
        line="${line}|${arg}"
    fi
done
printf '%s\n' "$line" >> "$FAKE_SYSTEMCTL_LOG"
if [ "$#" -eq 2 ] && [ "$1" = "--user" ] && [ "$2" = "daemon-reload" ]; then
    if [ "${FAKE_SYSTEMCTL_FAIL_RELOAD:-0}" = "1" ]; then
        printf '%s\n' "模拟 daemon-reload 失败" >&2
        exit 1
    fi
    exit 0
fi
if [ "$#" -eq 3 ] && [ "$1" = "--user" ] && [ "$2" = "enable" ]; then
    if [ "${FAKE_SYSTEMCTL_FAIL_ENABLE:-0}" = "1" ]; then
        printf '%s\n' "模拟 enable 失败" >&2
        exit 1
    fi
    # 模拟运行中的 user manager：按名称启用时只在它自己的配置目录中查找 unit；
    # 按绝对路径启用时文件存在即可，真实的 systemd 会先把它链接进该目录。
    case "$3" in
        /*)
            if [ -f "$3" ]; then
                exit 0
            fi
            printf 'Failed to enable unit: Unit file %s does not exist\n' "$3" >&2
            exit 1
            ;;
        *)
            if [ -f "$FAKE_SYSTEMCTL_MANAGER_UNIT_DIR/$3.service" ]; then
                exit 0
            fi
            printf 'Failed to enable unit: Unit %s.service does not exist\n' "$3" >&2
            exit 1
            ;;
    esac
fi
if [ "$#" -eq 3 ] && [ "$1" = "--user" ] && [ "$2" = "restart" ] && [ "$3" = "lattice.service" ]; then
    if [ "${FAKE_SYSTEMCTL_FAIL_RESTART:-0}" = "1" ]; then
        printf '%s\n' "模拟 restart 失败" >&2
        exit 1
    fi
    exit 0
fi
if [ "$#" -eq 3 ] && [ "$1" = "--user" ] && [ "$2" = "start" ] && [ "$3" = "lattice.service" ]; then
    if [ "${FAKE_SYSTEMCTL_FAIL_START:-0}" = "1" ]; then
        printf '%s\n' "模拟 start 失败" >&2
        exit 1
    fi
    exit 0
fi
if [ "$#" -eq 6 ] && [ "$1" = "--user" ] && [ "$2" = "show" ] && [ "$3" = "-p" ] && [ "$4" = "LoadState" ] && [ "$5" = "--value" ] && [ "$6" = "lattice.service" ]; then
    if [ "${FAKE_SYSTEMCTL_UNIT_NOT_FOUND:-0}" = "1" ]; then
        printf 'not-found\n'
    else
        printf 'loaded\n'
    fi
    exit 0
fi
printf '未知 systemctl 参数：%s\n' "$line" >&2
exit 99
"#;

struct InstallRig {
    lattice_bin: PathBuf,
    daemon_bin: PathBuf,
    systemctl_log: PathBuf,
    xdg_config_home: PathBuf,
}

impl InstallRig {
    fn setup(
        world: &ScenarioWorld,
        case_dir_name: &str,
        copy_daemon: bool,
    ) -> Result<Self, String> {
        let src_lattice = LatticeDriver::from_env()
            .map_err(|e| format!("读取 LATTICE_BIN 失败：{e}"))?
            .binary_path()
            .to_path_buf();
        let src_daemon = LatticeDaemonDriver::from_env()
            .map_err(|e| format!("读取 LATTICE_DAEMON_BIN 失败：{e}"))?
            .binary_path()
            .to_path_buf();

        let case_root = world.root().join(case_dir_name);
        let bin_dir = case_root.join("install-bin");
        let fake_sys_dir = case_root.join("fake-systemctl");
        let xdg_config_home = case_root.join("xdg-config");
        let systemctl_log = case_root.join("systemctl.log");

        fs::create_dir_all(&bin_dir).map_err(|e| format!("创建临时二进制目录失败：{e}"))?;
        fs::create_dir_all(&fake_sys_dir).map_err(|e| format!("创建假 systemctl 目录失败：{e}"))?;

        let lattice_bin = bin_dir.join("lattice");
        fs::copy(&src_lattice, &lattice_bin).map_err(|e| format!("复制 lattice 失败：{e}"))?;
        fs::set_permissions(&lattice_bin, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置 lattice 可执行权限失败：{e}"))?;

        let daemon_bin = bin_dir.join("lattice-daemon");
        if copy_daemon {
            fs::copy(&src_daemon, &daemon_bin)
                .map_err(|e| format!("复制 lattice-daemon 失败：{e}"))?;
            fs::set_permissions(&daemon_bin, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置 lattice-daemon 可执行权限失败：{e}"))?;
        }

        let fake_systemctl = fake_sys_dir.join("systemctl");
        fs::write(&fake_systemctl, FAKE_SYSTEMCTL_SCRIPT)
            .map_err(|e| format!("写入假 systemctl 失败：{e}"))?;
        fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置假 systemctl 权限失败：{e}"))?;

        // 将 PATH 仅设为假 systemctl 目录，彻底阻断落入宿主真实 systemctl 的可能。
        world.set_env("PATH", fake_sys_dir.display().to_string());
        world.set_env("XDG_CONFIG_HOME", xdg_config_home.display().to_string());
        world.set_env("FAKE_SYSTEMCTL_LOG", systemctl_log.display().to_string());
        // 运行中的 user manager 按它自己的环境查找 unit：这里固定为隔离 `HOME` 下的默认配置目录，
        // 与上面为命令行设置的 `XDG_CONFIG_HOME` 不同。
        world.set_env(
            "FAKE_SYSTEMCTL_MANAGER_UNIT_DIR",
            world
                .home()
                .join(".config")
                .join("systemd")
                .join("user")
                .display()
                .to_string(),
        );
        world.unset_env("FAKE_SYSTEMCTL_FAIL_RELOAD");
        world.unset_env("FAKE_SYSTEMCTL_FAIL_ENABLE");
        world.unset_env("FAKE_SYSTEMCTL_FAIL_RESTART");
        world.unset_env("FAKE_SYSTEMCTL_FAIL_START");
        world.unset_env("FAKE_SYSTEMCTL_UNIT_NOT_FOUND");

        Ok(Self {
            lattice_bin,
            daemon_bin,
            systemctl_log,
            xdg_config_home,
        })
    }

    fn unit_path(&self) -> PathBuf {
        self.xdg_config_home
            .join("systemd")
            .join("user")
            .join("lattice.service")
    }

    fn clear_systemctl_log(&self) {
        let _ = fs::remove_file(&self.systemctl_log);
    }

    fn systemctl_calls(&self) -> Vec<String> {
        match fs::read_to_string(&self.systemctl_log) {
            Ok(raw) => raw.lines().map(str::to_owned).collect(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("读取假 systemctl 日志失败：{err}"),
        }
    }

    fn run_lattice(
        &self,
        world: &ScenarioWorld,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutcome, String> {
        run_binary(world, &self.lattice_bin, args, timeout)
    }
}

fn run_binary(
    world: &ScenarioWorld,
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<CommandOutcome, String> {
    let mut cmd = world.command(binary);
    cmd.args(args);
    RunningCommand::spawn(cmd)
        .map_err(|e| format!("启动子进程 {} 失败：{e}", binary.display()))?
        .wait(Some(timeout))
        .map_err(|e| format!("等待子进程 {} 失败：{e}", binary.display()))
}

#[derive(Debug)]
struct BuildVersion {
    build_id: String,
    protocol: u8,
    store_format: Option<u32>,
}

fn read_binary_version(
    world: &ScenarioWorld,
    binary: &Path,
    timeout: Duration,
    evidence: &mut ScenarioEvidence,
) -> Result<BuildVersion, String> {
    let outcome = run_binary(world, binary, &["--version"], timeout)?;
    evidence.record_command("读取二进制构建身份与版本", &outcome);
    assert_exit_code(&outcome, 0).map_err(|e| e.to_string())?;
    if !outcome.stderr.is_empty() {
        return Err("版本输出的标准错误应为空".into());
    }
    let text = std::str::from_utf8(&outcome.stdout).map_err(|e| e.to_string())?;
    let (_, fields) = text
        .trim()
        .split_once("（构建 ")
        .ok_or("版本输出缺少构建身份")?;
    let fields = fields.strip_suffix('）').ok_or("版本输出缺少闭括号")?;
    let (build_id, versions) = fields
        .split_once("，IPC 协议 ")
        .ok_or("版本输出缺少协议号")?;
    let (protocol, store_format) = match versions.split_once("，会话库格式 ") {
        Some((protocol, store)) => (
            protocol,
            Some(store.parse::<u32>().map_err(|e| e.to_string())?),
        ),
        None => (versions, None),
    };
    Ok(BuildVersion {
        build_id: build_id.to_owned(),
        protocol: protocol.parse().map_err(|e| format!("协议号无效：{e}"))?,
        store_format,
    })
}

fn read_build_versions(
    rig: &InstallRig,
    world: &ScenarioWorld,
    budget: &ScenarioBudget,
    evidence: &mut ScenarioEvidence,
) -> Result<(BuildVersion, BuildVersion), String> {
    let frontend = read_binary_version(
        world,
        &rig.lattice_bin,
        budget.cap_timeout(Duration::from_secs(10)),
        evidence,
    )?;
    let daemon = read_binary_version(
        world,
        &rig.daemon_bin,
        budget.cap_timeout(Duration::from_secs(10)),
        evidence,
    )?;
    if frontend.build_id != daemon.build_id
        || frontend.protocol != daemon.protocol
        || daemon.store_format.is_none()
    {
        return Err(format!(
            "场景需要同批前后台构建且后台声明会话库格式：{frontend:?}，{daemon:?}"
        ));
    }
    Ok((frontend, daemon))
}

fn assert_status_identity(
    status: &serde_json::Value,
    version: &BuildVersion,
) -> Result<(), String> {
    let fields = [
        "epoch",
        "build_id",
        "protocol_version",
        "store_format_version",
        "stopping",
        "owners",
        "unconfirmed_operations",
        "components",
    ];
    if status.as_object().map(|object| object.len()) != Some(fields.len())
        || fields.iter().any(|field| status.get(field).is_none())
    {
        return Err(format!("后台状态应包含完整八个字段：{status}"));
    }
    if status["build_id"] != version.build_id
        || status["protocol_version"] != version.protocol
        || status["store_format_version"].as_u64() != version.store_format.map(u64::from)
    {
        return Err(format!(
            "后台状态的身份与 --version 不一致：{status}，{version:?}"
        ));
    }
    Ok(())
}

fn expected_unit_text(daemon_exec: &str, state_root_exec: &str, drain: &str, stop: &str) -> String {
    format!(
        "[Unit]\n\
StartLimitIntervalSec=120\n\
StartLimitBurst=5\n\
\n\
[Service]\n\
Type=notify\n\
ExecStart={daemon_exec} --state-root {state_root_exec} --drain-timeout {drain}\n\
TimeoutStopSec={stop}\n\
NotifyAccess=main\n\
Restart=on-failure\n\
RestartSec=5\n\
RestartPreventExitStatus=2 3 4 SIGKILL\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

/// 异版协议模拟对端句柄：`accept`、读写与线程退出共用同一个 `deadline`，并在提前析构时唤醒退出。
struct IncompatiblePeerFixture {
    cli_done: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Result<(u8, u8), String>>>,
}

impl IncompatiblePeerFixture {
    fn spawn(listener: UnixListener, timeout: Duration, version_delta: i8) -> Result<Self, String> {
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置模拟 socket 非阻塞失败：{e}"))?;
        let deadline = Instant::now() + timeout;
        let cli_done = Arc::new(AtomicBool::new(false));
        let done_in_thread = Arc::clone(&cli_done);

        let handle = std::thread::spawn(move || -> Result<(u8, u8), String> {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if done_in_thread.load(Ordering::Acquire) {
                            match listener.accept() {
                                Ok((stream, _)) => break stream,
                                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                    return Err(
                                        "CLI 已结束，但未连接状态根 api.sock 探测异版协议后台"
                                            .to_owned(),
                                    );
                                }
                                Err(err) => {
                                    return Err(format!("异版协议模拟 socket accept 失败：{err}"));
                                }
                            }
                        }
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "等待 CLI 连接异版协议模拟 socket 超出期限（{timeout:?}）"
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(format!("异版协议模拟 socket accept 失败：{err}")),
                }
            };

            stream
                .set_nonblocking(false)
                .map_err(|e| format!("切换模拟连接为带超时阻塞模式失败：{e}"))?;
            apply_stream_deadline(&stream, deadline)?;

            let mut req_magic = [0_u8; 8];
            stream
                .read_exact(&mut req_magic)
                .map_err(|e| format!("期限内读取客户端探测帧魔数失败：{e}"))?;

            if &req_magic[..7] != b"LTLOCAL" {
                return Err(format!("客户端请求魔数无效：{req_magic:?}"));
            }
            let frontend_version = req_magic[7];
            let peer_version = frontend_version
                .checked_add_signed(version_delta)
                .ok_or_else(|| "模拟对端协议号超出字节范围".to_owned())?;
            let mut peer_magic = req_magic;
            peer_magic[7] = peer_version;
            let mut frame = peer_magic.to_vec();
            frame.extend_from_slice(&4_u32.to_be_bytes());
            frame.extend_from_slice(b"null");
            apply_stream_deadline(&stream, deadline)?;
            stream
                .write_all(&frame)
                .map_err(|e| format!("期限内写入异版协议帧失败：{e}"))?;
            stream
                .flush()
                .map_err(|e| format!("刷新异版协议帧失败：{e}"))?;
            let _ = stream.shutdown(std::net::Shutdown::Write);

            let mut sink = [0_u8; 256];
            loop {
                apply_stream_deadline(&stream, deadline)?;
                match stream.read(&mut sink) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        return Err(format!("等待客户端关闭异版协议探测连接超时：{err}"));
                    }
                    Err(_) => break,
                }
            }
            Ok((frontend_version, peer_version))
        });

        Ok(Self {
            cli_done,
            handle: Some(handle),
        })
    }

    fn finish_and_verify(mut self) -> Result<(u8, u8), String> {
        self.cli_done.store(true, Ordering::Release);
        let handle = self.handle.take().expect("模拟线程句柄存在");
        handle
            .join()
            .map_err(|_| "异版协议模拟线程发生 panic".to_owned())?
    }
}

impl Drop for IncompatiblePeerFixture {
    fn drop(&mut self) {
        self.cli_done.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct CompatiblePeerFixture {
    cli_done: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl CompatiblePeerFixture {
    fn spawn(
        listener: UnixListener,
        deadline: Instant,
        expect_store_format: bool,
    ) -> Result<Self, String> {
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置模拟 socket 非阻塞失败：{e}"))?;
        let cli_done = Arc::new(AtomicBool::new(false));
        let done_in_thread = Arc::clone(&cli_done);

        let handle = std::thread::spawn(move || -> Result<(), String> {
            let operations = if expect_store_format {
                vec!["status", "store_format", "im_ledger_format"]
            } else {
                vec!["status"]
            };
            for operation in operations {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            if done_in_thread.load(Ordering::Acquire) {
                                match listener.accept() {
                                    Ok((stream, _)) => break stream,
                                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                                        return Err(
                                        "CLI 已结束，但未连接状态根 api.sock 探测同协议异构建后台"
                                            .to_owned(),
                                    );
                                    }
                                    Err(err) => {
                                        return Err(format!(
                                            "同协议异构建模拟 socket accept 失败：{err}"
                                        ));
                                    }
                                }
                            }
                            if Instant::now() >= deadline {
                                return Err("等待 CLI 连接同协议异构建模拟 socket 超出期限".into());
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(err) => {
                            return Err(format!("同协议异构建模拟 socket accept 失败：{err}"));
                        }
                    }
                };

                stream
                    .set_nonblocking(false)
                    .map_err(|e| format!("切换模拟连接为带超时阻塞模式失败：{e}"))?;
                apply_stream_deadline(&stream, deadline)?;

                let mut req_magic = [0_u8; 8];
                stream
                    .read_exact(&mut req_magic)
                    .map_err(|e| format!("期限内读取客户端探测帧魔数失败：{e}"))?;

                if &req_magic[..7] != b"LTLOCAL" {
                    return Err(format!("客户端请求魔数无效：{req_magic:?}"));
                }
                let frontend_version = req_magic[7];
                let mut length = [0; 4];
                apply_stream_deadline(&stream, deadline)?;
                stream
                    .read_exact(&mut length)
                    .map_err(|e| format!("读取请求长度失败：{e}"))?;
                let mut request = vec![0; u32::from_be_bytes(length) as usize];
                apply_stream_deadline(&stream, deadline)?;
                stream
                    .read_exact(&mut request)
                    .map_err(|e| format!("读取请求 JSON 失败：{e}"))?;
                let request: serde_json::Value =
                    serde_json::from_slice(&request).map_err(|e| e.to_string())?;
                if request != serde_json::json!({"operation": operation}) {
                    return Err(format!("预期 {operation} 请求，实际：{request}"));
                }
                let response = match operation {
                    "store_format" => {
                        serde_json::json!({"response":"store_format", "value":{"status":"not_initialized"}})
                    }
                    "im_ledger_format" => {
                        serde_json::json!({"response":"im_ledger_format", "value":{"status":"not_initialized"}})
                    }
                    _ => serde_json::json!({
                        "response": "status",
                        "value": {
                            "epoch": "epoch-diff-build",
                            "build_id": "000000000000",
                            "protocol_version": frontend_version,
                            "store_format_version": 13,
                            "stopping": false,
                            "owners": 0,
                            "unconfirmed_operations": 0,
                            "components": [],
                        },
                    }),
                };
                let payload = serde_json::to_vec(&serde_json::json!({
                    "message_id": 0,
                    "offset": 0,
                    "json_fragment": response.to_string(),
                    "complete": true,
                }))
                .map_err(|e| e.to_string())?;
                let mut frame = req_magic.to_vec();
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(&payload);
                apply_stream_deadline(&stream, deadline)?;
                stream
                    .write_all(&frame)
                    .map_err(|e| format!("期限内写入同协议异构建帧失败：{e}"))?;
                stream
                    .flush()
                    .map_err(|e| format!("刷新同协议异构建帧失败：{e}"))?;
                let _ = stream.shutdown(std::net::Shutdown::Write);

                let mut sink = [0_u8; 256];
                loop {
                    apply_stream_deadline(&stream, deadline)?;
                    match stream.read(&mut sink) {
                        Ok(0) => break,
                        Ok(_) => continue,
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            return Err(format!("等待客户端关闭同协议异构建探测连接超时：{err}"));
                        }
                        Err(_) => break,
                    }
                }
            }
            loop {
                match listener.accept() {
                    Ok(_) => return Err("CLI 发出了计划外的额外连接".into()),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if done_in_thread.load(Ordering::Acquire) {
                            break;
                        }
                        if Instant::now() >= deadline {
                            return Err("等待 CLI 完成超出期限".into());
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => return Err(format!("核对额外连接失败：{error}")),
                }
            }
            Ok(())
        });

        Ok(Self {
            cli_done,
            handle: Some(handle),
        })
    }

    fn finish_and_verify(mut self) -> Result<(), String> {
        self.cli_done.store(true, Ordering::Release);
        let handle = self.handle.take().expect("模拟线程句柄存在");
        handle
            .join()
            .map_err(|_| "同协议异构建模拟线程发生 panic".to_owned())?
    }
}

impl Drop for CompatiblePeerFixture {
    fn drop(&mut self) {
        self.cli_done.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn apply_stream_deadline(stream: &UnixStream, deadline: Instant) -> Result<(), String> {
    let now = Instant::now();
    if now >= deadline {
        return Err("模拟连接读写超出截止时间".into());
    }
    let remaining = (deadline - now).max(Duration::from_millis(1));
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|e| format!("设置模拟连接读超时失败：{e}"))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|e| format!("设置模拟连接写超时失败：{e}"))?;
    Ok(())
}

#[test]
fn fast_daemon_install_writes_unit_and_enables_service() {
    let spec = ScenarioSpec::direct_local("daemon-install-success");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();

    let result = (|| -> Result<(), String> {
        let rig = InstallRig::setup(&world, "default-case", true)?;
        read_build_versions(&rig, &world, &budget, &mut evidence)?;
        // 假 systemctl 不会真正启动 unit；显式启动兼容后台，模拟 `Type=notify` 服务在 systemctl 返回时已经监听。
        world
            .start_daemon()
            .map_err(|e| format!("显式启动场景后台失败：{e}"))?;
        let state_root = world
            .session_store_dir()
            .parent()
            .expect("状态根目录")
            .to_path_buf();

        // 1. 默认排空上限（60s -> TimeoutStopSec=90s），且自动创建缺失的 systemd/user 目录。
        budget.check(&spec.name);
        let out = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("执行默认 lattice daemon install", &out);
        assert_exit_code(&out, 0).map_err(|e| e.to_string())?;

        let unit_path = rig.unit_path();
        assert_stdout_contains_all(&out, &[&unit_path.display().to_string()])
            .map_err(|e| e.to_string())?;
        assert_stdout_has_line(&out, "已启用并启动服务 lattice.service")?;
        if !out.stderr.is_empty() {
            return Err(format!(
                "成功安装时标准错误应为空，实际：{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        // unit 写在与 manager 不同的 `XDG_CONFIG_HOME` 下；按名称启用会报 unit 不存在，
        // 必须按 unit 文件的绝对路径启用，再经 restart 启动或重启最新服务。
        let expected_calls = [
            "--user|daemon-reload".to_string(),
            format!("--user|enable|{}", unit_path.display()),
            "--user|restart|lattice.service".to_string(),
        ];
        if rig.systemctl_calls() != expected_calls {
            return Err(format!(
                "systemctl 调用顺序不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        let unit_body =
            fs::read_to_string(&unit_path).map_err(|e| format!("读取 unit 文件失败：{e}"))?;
        let expected = expected_unit_text(
            &rig.daemon_bin.display().to_string(),
            &state_root.display().to_string(),
            "60s",
            "90s",
        );
        if unit_body != expected {
            return Err(format!(
                "默认 unit 内容与 ADR 0011 第 3 节不一致：\n实际：\n{unit_body}\n预期：\n{expected}"
            ));
        }

        // 确认原子重命名没有遗留临时文件。
        for entry in fs::read_dir(unit_path.parent().unwrap()).map_err(|e| e.to_string())? {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            if name.to_string_lossy().contains(".tmp.") {
                return Err(format!("systemd/user 目录下残留临时文件：{name:?}"));
            }
        }

        // 2. 非整秒 `--drain-timeout 300ms` -> `TimeoutStopSec=30300ms`。
        budget.check(&spec.name);
        rig.clear_systemctl_log();
        let ms_out = rig.run_lattice(
            &world,
            &["daemon", "install", "--drain-timeout", "300ms"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("执行 300ms 排空上限的 lattice daemon install", &ms_out);
        assert_exit_code(&ms_out, 0).map_err(|e| e.to_string())?;
        if rig.systemctl_calls() != expected_calls {
            return Err(format!(
                "300ms 安装的 systemctl 调用顺序不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }
        let ms_unit =
            fs::read_to_string(&unit_path).map_err(|e| format!("读取 300ms unit 失败：{e}"))?;
        let expected_ms = expected_unit_text(
            &rig.daemon_bin.display().to_string(),
            &state_root.display().to_string(),
            "300ms",
            "30300ms",
        );
        if ms_unit != expected_ms {
            return Err(format!(
                "300ms unit 内容不符合预期：\n实际：\n{ms_unit}\n预期：\n{expected_ms}"
            ));
        }

        // 3. 未设置 `XDG_CONFIG_HOME` 时回退到隔离 `$HOME/.config/systemd/user/lattice.service`。
        budget.check(&spec.name);
        rig.clear_systemctl_log();
        world.unset_env("XDG_CONFIG_HOME");
        let home_unit_path = world
            .home()
            .join(".config")
            .join("systemd")
            .join("user")
            .join("lattice.service");
        let home_out = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("未设置 XDG_CONFIG_HOME 时执行 install", &home_out);
        assert_exit_code(&home_out, 0).map_err(|e| e.to_string())?;
        assert_stdout_contains_all(&home_out, &[&home_unit_path.display().to_string()])
            .map_err(|e| e.to_string())?;
        if !home_unit_path.is_file() {
            return Err(format!(
                "回退路径下未写出 unit 文件：{}",
                home_unit_path.display()
            ));
        }
        // unit 已在 manager 的配置目录中时，按路径启用并重启同样成功。
        let expected_home_calls = [
            "--user|daemon-reload".to_string(),
            format!("--user|enable|{}", home_unit_path.display()),
            "--user|restart|lattice.service".to_string(),
        ];
        if rig.systemctl_calls() != expected_home_calls {
            return Err(format!(
                "回退路径安装的 systemctl 调用顺序不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 4. `lattice daemon start` 与 `lattice daemon restart` 热路径均只发一次 systemctl 调用。
        for (subcmd, expected_call, expected_stdout) in [
            (
                "start",
                "--user|start|lattice.service",
                "已启动服务 lattice.service",
            ),
            (
                "restart",
                "--user|restart|lattice.service",
                "已重启服务 lattice.service",
            ),
        ] {
            budget.check(&spec.name);
            rig.clear_systemctl_log();
            let out = rig.run_lattice(
                &world,
                &["daemon", subcmd],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("执行 lattice daemon {subcmd}"), &out);
            assert_exit_code(&out, 0).map_err(|e| format!("{subcmd}: {e}"))?;
            assert_stdout_has_line(&out, expected_stdout).map_err(|e| format!("{subcmd}: {e}"))?;
            if !out.stderr.is_empty() {
                return Err(format!(
                    "同批构建 {subcmd} 的标准错误应为空：{:?}",
                    out.stderr
                ));
            }
            if rig.systemctl_calls() != [expected_call] {
                return Err(format!(
                    "daemon {subcmd} 的 systemctl 调用不符合预期：{:?}",
                    rig.systemctl_calls()
                ));
            }
        }

        let stop = rig.run_lattice(
            &world,
            &["daemon", "stop"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("停止默认场景后台", &stop);
        assert_exit_code(&stop, 0).map_err(|e| e.to_string())?;
        world
            .daemon_departed()
            .map_err(|errs| format!("后台退场核验失败：{errs:?}"))?;

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_daemon_install_rejects_bad_daemon_binary_or_overflow_without_side_effects() {
    let spec = ScenarioSpec::direct_local("daemon-install-prechecks");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();

    let result = (|| -> Result<(), String> {
        // 1. 同目录缺失 `lattice-daemon`：退出 2，不写 unit，不调用 systemctl。
        budget.check(&spec.name);
        let missing_rig = InstallRig::setup(&world, "missing-daemon", false)?;
        let invalid_start = missing_rig.run_lattice(
            &world,
            &["daemon", "start", "--upgrade-store"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("start 拒绝升级选项且不调用 systemctl", &invalid_start);
        assert_exit_code(&invalid_start, 2).map_err(|e| e.to_string())?;
        assert_stderr_contains(&invalid_start, "未知参数").map_err(|e| e.to_string())?;
        assert_stderr_contains(&invalid_start, "lattice daemon start --help")
            .map_err(|e| e.to_string())?;
        if !missing_rig.systemctl_calls().is_empty() {
            return Err("start 参数错误不应调用 systemctl".into());
        }

        let out_missing = missing_rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("缺失同目录 lattice-daemon 时执行 install", &out_missing);
        assert_exit_code(&out_missing, 2).map_err(|e| e.to_string())?;
        assert_stderr_contains(&out_missing, "lattice-daemon").map_err(|e| e.to_string())?;
        if missing_rig.unit_path().exists() {
            return Err("缺失 lattice-daemon 时不应写出 unit 文件".into());
        }
        if !missing_rig.systemctl_calls().is_empty() {
            return Err(format!(
                "缺失 lattice-daemon 时不应调用 systemctl：{:?}",
                missing_rig.systemctl_calls()
            ));
        }

        // 2. 同目录 `lattice-daemon` 是目录而非普通文件：退出 2，无副作用。
        budget.check(&spec.name);
        fs::create_dir_all(&missing_rig.daemon_bin).map_err(|e| e.to_string())?;
        let out_dir = missing_rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("同目录 lattice-daemon 为目录时执行 install", &out_dir);
        assert_exit_code(&out_dir, 2).map_err(|e| e.to_string())?;
        assert_stderr_contains(&out_dir, "不是普通文件").map_err(|e| e.to_string())?;
        if missing_rig.unit_path().exists() || !missing_rig.systemctl_calls().is_empty() {
            return Err("同目录 lattice-daemon 为目录时不应写 unit 或调用 systemctl".into());
        }

        // 3. 同目录 `lattice-daemon` 完全无执行位（0644）：退出 2，无副作用。
        budget.check(&spec.name);
        let nonexec_rig = InstallRig::setup(&world, "nonexec-daemon", true)?;
        fs::set_permissions(&nonexec_rig.daemon_bin, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        let out_nonexec = nonexec_rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "同目录 lattice-daemon 权限 0644 时执行 install",
            &out_nonexec,
        );
        assert_exit_code(&out_nonexec, 2).map_err(|e| e.to_string())?;
        assert_stderr_contains(&out_nonexec, "可执行权限").map_err(|e| e.to_string())?;
        if nonexec_rig.unit_path().exists() || !nonexec_rig.systemctl_calls().is_empty() {
            return Err("同目录 lattice-daemon 权限 0644 时不应写 unit 或调用 systemctl".into());
        }

        // 4. 权限 `0641`、属主为当前用户的 `lattice-daemon`（仅 other 具执行位，当前用户不可执行）：退出 2，无副作用。
        budget.check(&spec.name);
        let mode_0641_rig = InstallRig::setup(&world, "mode-0641-daemon", true)?;
        fs::set_permissions(&mode_0641_rig.daemon_bin, fs::Permissions::from_mode(0o641))
            .map_err(|e| e.to_string())?;
        let owner_uid = fs::metadata(&mode_0641_rig.daemon_bin)
            .map_err(|e| e.to_string())?
            .uid();
        if owner_uid == 0 {
            return Err(
                "测试不应以 root 身份运行，无法验证属主 0641 的有效身份可执行性检查".into(),
            );
        }
        let out_0641 = mode_0641_rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "属主为当前用户且权限为 0641 的 lattice-daemon 执行 install",
            &out_0641,
        );
        assert_exit_code(&out_0641, 2).map_err(|e| e.to_string())?;
        assert_stderr_contains(&out_0641, "可执行权限").map_err(|e| e.to_string())?;
        if mode_0641_rig.unit_path().exists() {
            return Err("权限 0641 的 lattice-daemon 不应写出 unit 文件".into());
        }
        if !mode_0641_rig.systemctl_calls().is_empty() {
            return Err(format!(
                "权限 0641 的 lattice-daemon 不应调用 systemctl：{:?}",
                mode_0641_rig.systemctl_calls()
            ));
        }

        // 5. `--drain-timeout` 解析溢出或加 30 秒后溢出，以及 `install --json`：退出 2，不写 unit，不调用 systemctl。
        let overflow_rig = InstallRig::setup(&world, "overflow-case", true)?;
        for (label, bad_args, check_json) in [
            (
                "u64 解析溢出",
                vec![
                    "daemon",
                    "install",
                    "--drain-timeout",
                    "18446744073709551616s",
                ],
                false,
            ),
            (
                "秒数加 30 秒溢出",
                vec![
                    "daemon",
                    "install",
                    "--drain-timeout",
                    "18446744073709551600s",
                ],
                false,
            ),
            (
                "毫秒数加 30 秒溢出",
                vec![
                    "daemon",
                    "install",
                    "--drain-timeout",
                    "18446744073709551600ms",
                ],
                false,
            ),
            (
                "install --json 无副作用拒绝",
                vec!["daemon", "install", "--json"],
                true,
            ),
            (
                "start --json 无副作用拒绝",
                vec!["daemon", "start", "--json"],
                true,
            ),
            (
                "restart --json 无副作用拒绝",
                vec!["daemon", "restart", "--json"],
                true,
            ),
        ] {
            budget.check(&spec.name);
            let out = overflow_rig.run_lattice(
                &world,
                &bad_args,
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("预检拒绝无副作用校验（{label}）"), &out);
            assert_exit_code(&out, 2).map_err(|e| format!("{label}: {e}"))?;
            if check_json {
                let parsed: serde_json::Value =
                    serde_json::from_slice(&out.stdout).map_err(|e| format!("{label}: {e}"))?;
                let msg = parsed["message"]
                    .as_str()
                    .ok_or_else(|| format!("{label}: 缺少 message：{parsed}"))?;
                if !msg.contains("不支持 `--json`") {
                    return Err(format!("{label}: 错误未说明不支持 --json：{msg}"));
                }
            } else {
                assert_stderr_contains(&out, "溢出").map_err(|e| format!("{label}: {e}"))?;
            }
            if overflow_rig.unit_path().exists() {
                return Err(format!("{label}: 拒绝时不应写出 unit 文件"));
            }
            if !overflow_rig.systemctl_calls().is_empty() {
                return Err(format!(
                    "{label}: 拒绝时不应调用 systemctl：{:?}",
                    overflow_rig.systemctl_calls()
                ));
            }
        }

        // 6. `XDG_STATE_HOME` 与 `HOME` 均不可用：三条入口在调用 systemctl 前以 2 退出。
        world.unset_env("HOME");
        world.unset_env("XDG_STATE_HOME");
        overflow_rig.clear_systemctl_log();
        let unresolved_result = (|| -> Result<(), String> {
            for subcmd in ["install", "start", "restart"] {
                budget.check(&spec.name);
                let out = overflow_rig.run_lattice(
                    &world,
                    &["daemon", subcmd],
                    budget.cap_timeout(spec.step_timeout()),
                )?;
                evidence.record_command(format!("状态根不可解析时执行 daemon {subcmd}"), &out);
                assert_exit_code(&out, 2).map_err(|e| format!("{subcmd}: {e}"))?;
                assert_stderr_contains(&out, "无法解析状态根目录")
                    .map_err(|e| format!("{subcmd}: {e}"))?;
                if overflow_rig.unit_path().exists() {
                    return Err(format!("{subcmd}: 状态根不可解析时不应写出 unit 文件"));
                }
                if !overflow_rig.systemctl_calls().is_empty() {
                    return Err(format!(
                        "{subcmd}: 状态根不可解析时不应调用 systemctl：{:?}",
                        overflow_rig.systemctl_calls()
                    ));
                }
            }
            Ok(())
        })();
        world.set_env("HOME", world.home().display().to_string());
        world.set_env(
            "XDG_STATE_HOME",
            world.home().join(".local/state").display().to_string(),
        );
        unresolved_result?;

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_daemon_install_handles_daemon_reload_and_enable_failures_and_chinese_status_output() {
    let spec = ScenarioSpec::direct_local("daemon-install-systemctl-failures");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();

    let result = (|| -> Result<(), String> {
        let rig = InstallRig::setup(&world, "failure-case", true)?;
        let (_, daemon_version) = read_build_versions(&rig, &world, &budget, &mut evidence)?;
        let unit_str = rig.unit_path().display().to_string();

        // 1. `daemon-reload` 失败：退出 1，unit 已写出，不再执行 `enable --now`。
        budget.check(&spec.name);
        world.set_env("FAKE_SYSTEMCTL_FAIL_RELOAD", "1");
        let reload_fail = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("daemon-reload 失败时执行 install", &reload_fail);
        assert_exit_code(&reload_fail, 1).map_err(|e| e.to_string())?;
        if !rig.unit_path().is_file() {
            return Err("daemon-reload 失败前应已写出 unit 文件".into());
        }
        assert_stderr_contains(&reload_fail, &unit_str).map_err(|e| e.to_string())?;
        assert_stderr_contains(&reload_fail, "daemon-reload").map_err(|e| e.to_string())?;
        if rig.systemctl_calls() != ["--user|daemon-reload"] {
            return Err(format!(
                "daemon-reload 失败后不应继续调用 enable：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 1b. `enable` 失败：退出 1，unit 已写出，不再执行 `restart`。
        budget.check(&spec.name);
        rig.clear_systemctl_log();
        world.unset_env("FAKE_SYSTEMCTL_FAIL_RELOAD");
        world.set_env("FAKE_SYSTEMCTL_FAIL_ENABLE", "1");
        let enable_fail = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("enable 失败时执行 install", &enable_fail);
        assert_exit_code(&enable_fail, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&enable_fail, "systemctl --user enable")
            .map_err(|e| e.to_string())?;
        if rig.systemctl_calls()
            != [
                "--user|daemon-reload".to_string(),
                format!("--user|enable|{unit_str}"),
            ]
        {
            return Err(format!(
                "enable 失败后不应继续调用 restart：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 2. `restart` 失败且无运行中后台：退出 1，提示 `systemctl --user status lattice`。
        budget.check(&spec.name);
        rig.clear_systemctl_log();
        world.unset_env("FAKE_SYSTEMCTL_FAIL_ENABLE");
        world.set_env("FAKE_SYSTEMCTL_FAIL_RESTART", "1");
        let restart_no_daemon = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("无后台时 install 的 restart 失败", &restart_no_daemon);
        assert_exit_code(&restart_no_daemon, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_no_daemon, &unit_str).map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_no_daemon, "systemctl --user status lattice")
            .map_err(|e| e.to_string())?;
        if rig.systemctl_calls()
            != [
                "--user|daemon-reload".to_string(),
                format!("--user|enable|{unit_str}"),
                "--user|restart|lattice.service".to_string(),
            ]
        {
            return Err(format!(
                "install restart 失败时应按顺序调用三条命令：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 2b. 未安装 unit（LoadState=not-found）时执行 `start` / `restart`：退出 1 并提示 `lattice daemon install`。
        world.set_env("FAKE_SYSTEMCTL_FAIL_START", "1");
        world.set_env("FAKE_SYSTEMCTL_UNIT_NOT_FOUND", "1");
        for subcmd in ["start", "restart"] {
            budget.check(&spec.name);
            rig.clear_systemctl_log();
            let not_installed = rig.run_lattice(
                &world,
                &["daemon", subcmd],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(
                format!("未安装 unit 时执行 daemon {subcmd}"),
                &not_installed,
            );
            assert_exit_code(&not_installed, 1).map_err(|e| format!("{subcmd}: {e}"))?;
            assert_stderr_contains(&not_installed, "lattice daemon install")
                .map_err(|e| format!("{subcmd}: {e}"))?;
        }
        world.unset_env("FAKE_SYSTEMCTL_UNIT_NOT_FOUND");

        // 顺带核验无后台时人类可读的 `lattice daemon status` 输出中文错误且无英文 `error:` 前缀。
        budget.check(&spec.name);
        let status_not_running = rig.run_lattice(
            &world,
            &["daemon", "status"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("无后台时执行人类可读 daemon status", &status_not_running);
        assert_exit_code(&status_not_running, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&status_not_running, "错误：").map_err(|e| e.to_string())?;
        if String::from_utf8_lossy(&status_not_running.stderr).contains("error:") {
            return Err(format!(
                "daemon status 错误输出不应含英文 `error:`：{}",
                String::from_utf8_lossy(&status_not_running.stderr)
            ));
        }

        // 3. `install` 的 `restart` 与 `daemon start` 失败且状态根上有运行中后台：报出对端 pid，提示先 `lattice daemon stop` 再 `lattice daemon start`。
        budget.check(&spec.name);
        world
            .start_daemon()
            .map_err(|e| format!("显式启动场景后台失败：{e}"))?;
        let daemon_pid = world.daemon_pgid().ok_or("未取得场景后台进程号")?;
        let expected_pid_fragment = format!("对端进程号：{daemon_pid}");

        for (label, args) in [
            (
                "有后台运行时 install 的 restart 失败",
                &["daemon", "install"][..],
            ),
            ("有后台运行时 daemon start 失败", &["daemon", "start"][..]),
        ] {
            rig.clear_systemctl_log();
            let conflict_out =
                rig.run_lattice(&world, args, budget.cap_timeout(spec.step_timeout()))?;
            evidence.record_command(label, &conflict_out);
            assert_exit_code(&conflict_out, 1).map_err(|e| format!("{label}: {e}"))?;
            assert_stderr_contains(&conflict_out, &expected_pid_fragment)
                .map_err(|e| format!("{label}: {e}"))?;
            assert_stderr_contains(&conflict_out, "lattice daemon stop")
                .map_err(|e| format!("{label}: {e}"))?;
            assert_stderr_contains(&conflict_out, "lattice daemon start")
                .map_err(|e| format!("{label}: {e}"))?;
        }
        world.unset_env("FAKE_SYSTEMCTL_FAIL_START");

        // 核验状态身份字段与后台 --version 一致，以及 stop 人类可读输出保持单行。
        budget.check(&spec.name);
        let human_status = rig.run_lattice(
            &world,
            &["daemon", "status"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("有后台时执行人类可读 daemon status", &human_status);
        assert_exit_code(&human_status, 0).map_err(|e| e.to_string())?;
        assert_stdout_contains_all(
            &human_status,
            &[
                "后台状态：运行中",
                "代次：",
                "在途执行者：",
                "未确认收尾操作：",
                &format!("构建身份：{}", daemon_version.build_id),
                &format!("IPC 协议：{}", daemon_version.protocol),
                &format!("会话库格式：{}", daemon_version.store_format.unwrap()),
                "组件：无",
            ],
        )
        .map_err(|e| e.to_string())?;

        budget.check(&spec.name);
        let json_status = LatticeDriver::from_env()
            .map_err(|e| e.to_string())?
            .run(
                &world,
                &LatticeCommand {
                    args: vec!["--json".into(), "daemon".into(), "status".into()],
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
            )
            .map_err(|e| e.to_string())?;
        evidence.record_command("有后台时执行 --json daemon status", &json_status);
        assert_exit_code(&json_status, 0).map_err(|e| e.to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&json_status.stdout).map_err(|e| e.to_string())?;
        assert_status_identity(&parsed, &daemon_version)?;
        if !human_status.stderr.is_empty() || !json_status.stderr.is_empty() {
            return Err("状态查询的标准错误应为空".into());
        }

        budget.check(&spec.name);
        let human_stop = rig.run_lattice(
            &world,
            &["daemon", "stop"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("执行人类可读 daemon stop", &human_stop);
        assert_exit_code(&human_stop, 0).map_err(|e| e.to_string())?;
        assert_stdout_contains_all(
            &human_stop,
            &[
                "后台已停止",
                "代次：",
                "剩余在途执行者：",
                "未确认收尾操作：",
            ],
        )
        .map_err(|e| e.to_string())?;
        world
            .daemon_departed()
            .map_err(|errs| format!("后台退场核验失败：{errs:?}"))?;

        if String::from_utf8_lossy(&human_stop.stdout).lines().count() != 1 {
            return Err("人类可读 stop 应保持单行输出".into());
        }
        world
            .start_daemon()
            .map_err(|e| format!("重启场景后台失败：{e}"))?;
        let json_stop = rig.run_lattice(
            &world,
            &["--json", "daemon", "stop"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("同版本后台执行 --json daemon stop", &json_stop);
        assert_exit_code(&json_stop, 0).map_err(|e| e.to_string())?;
        let stopped: serde_json::Value =
            serde_json::from_slice(&json_stop.stdout).map_err(|e| e.to_string())?;
        assert_status_identity(&stopped, &daemon_version)?;
        if stopped["stopping"] != true || !json_stop.stderr.is_empty() {
            return Err(format!(
                "同版本 stop 应返回停机状态且标准错误为空：{stopped}"
            ));
        }
        world
            .daemon_departed()
            .map_err(|errs| format!("后台退场核验失败：{errs:?}"))?;

        // 4. `restart` 失败且状态根上为旧协议后台：accept、读写与线程退出共用有界期限，
        // 保留版本不兼容诊断与对端 pid，不说成“没有后台”。
        budget.check(&spec.name);
        let short_state = tempfile::Builder::new()
            .prefix("ltc-incompat-")
            .tempdir_in("/tmp")
            .map_err(|e| format!("创建短路径状态根失败：{e}"))?;
        let lattice_root = short_state.path().join("lattice");
        let local_dir = lattice_root.join("local");
        fs::create_dir_all(&local_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&lattice_root, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        fs::set_permissions(&local_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let sock_path = local_dir.join("api.sock");
        let listener = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;

        let fixture_timeout = budget.cap_timeout(Duration::from_secs(10));
        let peer_fixture = IncompatiblePeerFixture::spawn(listener, fixture_timeout, -1)?;

        world.set_env("XDG_STATE_HOME", short_state.path().display().to_string());
        rig.clear_systemctl_log();
        let enable_incompat = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("旧协议后台占用时 restart 失败", &enable_incompat);
        let (frontend_version, peer_version) = peer_fixture.finish_and_verify()?;
        assert_stderr_contains(
            &enable_incompat,
            &format!("后台协议 {peer_version}，本前端 {frontend_version}"),
        )
        .map_err(|e| e.to_string())?;

        assert_exit_code(&enable_incompat, 1).map_err(|e| e.to_string())?;
        let self_pid_fragment = format!("对端进程号：{}", std::process::id());
        assert_stderr_contains(&enable_incompat, "版本较旧且不兼容").map_err(|e| e.to_string())?;
        assert_stderr_contains(&enable_incompat, &self_pid_fragment).map_err(|e| e.to_string())?;
        assert_stderr_contains(&enable_incompat, "lattice daemon start")
            .map_err(|e| e.to_string())?;
        let incompat_stderr = String::from_utf8_lossy(&enable_incompat.stderr);
        if incompat_stderr.contains("status lattice")
            || incompat_stderr.contains("没有后台")
            || incompat_stderr.contains("旧二进制")
        {
            return Err(format!("版本不兼容后台诊断不符合预期：{incompat_stderr}"));
        }

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_daemon_service_actions_verify_backend_after_systemctl_success() {
    let spec = ScenarioSpec::direct_local("daemon-service-verify-after-success");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();

    let result = (|| -> Result<(), String> {
        let rig = InstallRig::setup(&world, "incompatible-after-success", true)?;
        let (frontend_version, _) = read_build_versions(&rig, &world, &budget, &mut evidence)?;
        let frontend_build_id = &frontend_version.build_id;
        if frontend_build_id == "000000000000" {
            return Err("异构建夹具身份必须与本前端不同".into());
        }

        // 1. 同协议后台应答时，成功核对不改变 `restart` 的既有成功文案与退出码。
        budget.check(&spec.name);
        world
            .start_daemon()
            .map_err(|e| format!("显式启动场景后台失败：{e}"))?;
        let restart_running = rig.run_lattice(
            &world,
            &["daemon", "restart"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("兼容后台运行时执行 daemon restart", &restart_running);
        if !restart_running.stderr.is_empty() {
            return Err(format!(
                "同批构建 restart 的标准错误应为空：{:?}",
                restart_running.stderr
            ));
        }
        assert_exit_code(&restart_running, 0).map_err(|e| e.to_string())?;
        assert_stdout_has_line(&restart_running, "已重启服务 lattice.service")
            .map_err(|e| e.to_string())?;

        let stop = rig.run_lattice(
            &world,
            &["daemon", "stop"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("停止兼容后台", &stop);
        assert_exit_code(&stop, 0).map_err(|e| e.to_string())?;
        world
            .daemon_departed()
            .map_err(|errs| format!("后台退场核验失败：{errs:?}"))?;

        // 2. 同一默认状态根上没有后台：systemctl 成功后三条入口都不能视为成功。
        let default_state_root = world
            .session_store_dir()
            .parent()
            .expect("默认状态根目录")
            .display()
            .to_string();

        budget.check(&spec.name);
        rig.clear_systemctl_log();
        let restart_missing = rig.run_lattice(
            &world,
            &["daemon", "restart"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("没有后台监听时执行 daemon restart", &restart_missing);
        assert_exit_code(&restart_missing, 1).map_err(|e| e.to_string())?;
        assert_stdout_lacks_line(&restart_missing, "已重启服务 lattice.service")?;
        assert_stderr_contains(
            &restart_missing,
            &format!(
                "已重启服务 lattice.service，但本前端的状态根 {default_state_root} 上没有后台在监听"
            ),
        )
        .map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_missing, "systemctl --user cat lattice")
            .map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_missing, "lattice daemon install")
            .map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_missing, "systemctl --user status lattice")
            .map_err(|e| e.to_string())?;
        if rig.systemctl_calls() != ["--user|restart|lattice.service"] {
            return Err(format!(
                "没有后台时 restart 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        budget.check(&spec.name);
        rig.clear_systemctl_log();
        let start_missing = rig.run_lattice(
            &world,
            &["daemon", "start"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("没有后台监听时执行 daemon start", &start_missing);
        assert_exit_code(&start_missing, 1).map_err(|e| e.to_string())?;
        assert_stdout_lacks_line(&start_missing, "已启动服务 lattice.service")?;
        assert_stderr_contains(
            &start_missing,
            &format!(
                "`systemctl --user start lattice.service` 执行成功，但本前端的状态根 {default_state_root} 上没有后台在监听"
            ),
        )
        .map_err(|e| e.to_string())?;
        if rig.systemctl_calls() != ["--user|start|lattice.service"] {
            return Err(format!(
                "没有后台时 start 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        budget.check(&spec.name);
        rig.clear_systemctl_log();
        let install_missing = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("没有后台监听时执行 daemon install", &install_missing);
        assert_exit_code(&install_missing, 1).map_err(|e| e.to_string())?;
        assert_stdout_lacks_line(&install_missing, "已启用并启动服务 lattice.service")?;
        assert_stderr_contains(&install_missing, &rig.unit_path().display().to_string())
            .map_err(|e| e.to_string())?;
        assert_stderr_contains(
            &install_missing,
            &format!(
                "并已重启服务 lattice.service，但刚写入 unit 的状态根 {default_state_root} 上没有后台在监听"
            ),
        )
        .map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_missing, "systemctl --user status lattice")
            .map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_missing, "systemctl --user cat lattice")
            .map_err(|e| e.to_string())?;
        if String::from_utf8_lossy(&install_missing.stderr).contains("lattice daemon install") {
            return Err("install 连不上后台时不应提示再次 install".into());
        }
        let expected_missing_install_calls = [
            "--user|daemon-reload".to_string(),
            format!("--user|enable|{}", rig.unit_path().display()),
            "--user|restart|lattice.service".to_string(),
        ];
        if rig.systemctl_calls() != expected_missing_install_calls {
            return Err(format!(
                "没有后台时 install 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 3. 换到短路径状态根，用每次只服务一条连接的旧协议对端模拟 systemctl 成功后仍留在旧后台。
        budget.check(&spec.name);
        let short_state = tempfile::Builder::new()
            .prefix("ltc-after-success-")
            .tempdir_in("/tmp")
            .map_err(|e| format!("创建短路径状态根失败：{e}"))?;
        let lattice_root = short_state.path().join("lattice");
        let local_dir = lattice_root.join("local");
        fs::create_dir_all(&local_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&lattice_root, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        fs::set_permissions(&local_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        world.set_env("XDG_STATE_HOME", short_state.path().display().to_string());

        let sock_path = local_dir.join("api.sock");
        let fixture_timeout = budget.cap_timeout(Duration::from_secs(10));
        let peer_pid_fragment = format!("对端进程号：{}", std::process::id());
        let peer_exe = std::env::current_exe()
            .map_err(|e| format!("读取测试进程可执行文件路径失败：{e}"))?
            .display()
            .to_string();
        let sibling_daemon = fs::canonicalize(&rig.daemon_bin)
            .map_err(|e| format!("规范化同目录 lattice-daemon 路径失败：{e}"))?
            .display()
            .to_string();
        let unit_path = rig.unit_path().display().to_string();

        let bind_peer_listener = || -> Result<UnixListener, String> {
            let _ = fs::remove_file(&sock_path);
            let listener = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            Ok(listener)
        };

        // 同协议异构建仍成功；restart/install 提示身份差异，start 保持无提示。
        let notice = format!(
            "运行中的后台与本前端协议兼容，但不是同一批构建（后台构建 000000000000，本前端 {frontend_build_id}）"
        );
        for action in ["restart", "install", "start"] {
            budget.check(&spec.name);
            let deadline = Instant::now() + budget.cap_timeout(Duration::from_secs(10));
            let peer =
                CompatiblePeerFixture::spawn(bind_peer_listener()?, deadline, action != "start")?;
            let outcome = rig.run_lattice(
                &world,
                &["daemon", action],
                deadline.saturating_duration_since(Instant::now()),
            )?;
            evidence.record_command(format!("同协议异构建后台执行 {action}"), &outcome);
            peer.finish_and_verify()?;
            assert_exit_code(&outcome, 0).map_err(|e| e.to_string())?;
            let success = match action {
                "restart" => "已重启服务 lattice.service",
                "install" => "已启用并启动服务 lattice.service",
                _ => "已启动服务 lattice.service",
            };
            assert_stdout_has_line(&outcome, success).map_err(|e| e.to_string())?;
            if action == "install" {
                assert_stdout_contains_all(&outcome, &[&unit_path]).map_err(|e| e.to_string())?;
            }
            if action == "start" {
                if !outcome.stderr.is_empty() {
                    return Err("start 不应输出构建差异提示".into());
                }
            } else {
                assert_stderr_has_line(&outcome, &notice).map_err(|e| e.to_string())?;
                if String::from_utf8_lossy(&outcome.stderr).contains("错误：") {
                    return Err("构建差异提示不应带错误前缀".into());
                }
            }
        }

        // restart：服务动作已执行，但应答进程仍是旧后台；指出实际运行文件并引导 install。
        let peer_fixture =
            IncompatiblePeerFixture::spawn(bind_peer_listener()?, fixture_timeout, -1)?;
        rig.clear_systemctl_log();
        let restart_out = rig.run_lattice(
            &world,
            &["daemon", "restart"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("旧协议后台应答时执行 daemon restart", &restart_out);
        let (frontend_version, peer_version) = peer_fixture.finish_and_verify()?;
        assert_stderr_contains(
            &restart_out,
            &format!("后台协议 {peer_version}，本前端 {frontend_version}"),
        )
        .map_err(|e| e.to_string())?;
        assert_exit_code(&restart_out, 1).map_err(|e| e.to_string())?;
        assert_stdout_lacks_line(&restart_out, "已重启服务 lattice.service")?;
        assert_stderr_contains(
            &restart_out,
            "已重启服务 lattice.service，但运行中的后台仍是较旧的不兼容版本",
        )
        .map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_out, &peer_pid_fragment).map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_out, &peer_exe).map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_out, &sibling_daemon).map_err(|e| e.to_string())?;
        assert_stderr_contains(&restart_out, "lattice daemon install")
            .map_err(|e| e.to_string())?;
        if String::from_utf8_lossy(&restart_out.stderr).contains("切换至新后台") {
            return Err(format!(
                "restart 成功后的旧后台诊断不应沿用切换提示：{}",
                String::from_utf8_lossy(&restart_out.stderr)
            ));
        }
        if rig.systemctl_calls() != ["--user|restart|lattice.service"] {
            return Err(format!(
                "restart 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        // install：三条 systemctl 均已成功，但运行文件不是刚写入 unit 的同目录后台；引导核对 unit 与 drop-in。
        let peer_fixture =
            IncompatiblePeerFixture::spawn(bind_peer_listener()?, fixture_timeout, -1)?;
        rig.clear_systemctl_log();
        let install_out = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("旧协议后台应答时执行 daemon install", &install_out);
        let (frontend_version, peer_version) = peer_fixture.finish_and_verify()?;
        assert_stderr_contains(
            &install_out,
            &format!("后台协议 {peer_version}，本前端 {frontend_version}"),
        )
        .map_err(|e| e.to_string())?;
        assert_exit_code(&install_out, 1).map_err(|e| e.to_string())?;
        assert_stdout_lacks_line(&install_out, "已启用并启动服务 lattice.service")?;
        assert_stderr_contains(&install_out, &unit_path).map_err(|e| e.to_string())?;
        assert_stderr_contains(
            &install_out,
            "并已重启服务 lattice.service，但运行中的后台仍是较旧的不兼容版本",
        )
        .map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_out, &peer_pid_fragment).map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_out, &peer_exe).map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_out, "刚写入 unit 的").map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_out, &sibling_daemon).map_err(|e| e.to_string())?;
        assert_stderr_contains(&install_out, "systemctl --user cat lattice")
            .map_err(|e| e.to_string())?;
        let install_stderr = String::from_utf8_lossy(&install_out.stderr);
        if install_stderr.contains("切换至新后台")
            || install_stderr.contains("lattice daemon install")
        {
            return Err(format!(
                "install 成功后的旧后台诊断不符合预期：{install_stderr}"
            ));
        }
        let expected_install_calls = [
            "--user|daemon-reload".to_string(),
            format!("--user|enable|{unit_path}"),
            "--user|restart|lattice.service".to_string(),
        ];
        if rig.systemctl_calls() != expected_install_calls {
            return Err(format!(
                "install 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        // start：可能是对已在运行旧服务的空操作；沿用普通不兼容诊断并引导 restart。
        let peer_fixture =
            IncompatiblePeerFixture::spawn(bind_peer_listener()?, fixture_timeout, -1)?;
        rig.clear_systemctl_log();
        let start_out = rig.run_lattice(
            &world,
            &["daemon", "start"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("旧协议后台应答时执行 daemon start", &start_out);
        let (frontend_version, peer_version) = peer_fixture.finish_and_verify()?;
        assert_stderr_contains(
            &start_out,
            &format!("后台协议 {peer_version}，本前端 {frontend_version}"),
        )
        .map_err(|e| e.to_string())?;
        assert_exit_code(&start_out, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(
            &start_out,
            "`systemctl --user start lattice.service` 执行成功，但运行中的后台版本较旧且不兼容",
        )
        .map_err(|e| e.to_string())?;
        assert_stderr_contains(&start_out, &peer_pid_fragment).map_err(|e| e.to_string())?;
        assert_stderr_contains(&start_out, "lattice daemon restart").map_err(|e| e.to_string())?;
        if rig.systemctl_calls() != ["--user|start|lattice.service"] {
            return Err(format!(
                "start 的 systemctl 调用不符合预期：{:?}",
                rig.systemctl_calls()
            ));
        }

        // 4. status 的文本与 JSON 错误保留双方协议号；更新后台的 status/restart 提示匹配前端。
        for (version_delta, args, label) in [
            (-1, vec!["daemon", "status"], "旧协议后台的 status 文本错误"),
            (
                -1,
                vec!["--json", "daemon", "status"],
                "旧协议后台的 status JSON 错误",
            ),
            (1, vec!["daemon", "status"], "新协议后台的 status 文本错误"),
            (1, vec!["daemon", "restart"], "新协议后台的 restart 错误"),
        ] {
            budget.check(&spec.name);
            let peer_fixture = IncompatiblePeerFixture::spawn(
                bind_peer_listener()?,
                budget.cap_timeout(Duration::from_secs(10)),
                version_delta,
            )?;
            let outcome =
                rig.run_lattice(&world, &args, budget.cap_timeout(spec.step_timeout()))?;
            evidence.record_command(label, &outcome);
            let (frontend_version, peer_version) = peer_fixture.finish_and_verify()?;
            assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
            let message = if args[0] == "--json" {
                let error: serde_json::Value = serde_json::from_slice(&outcome.stdout)
                    .map_err(|e| format!("解析 status JSON 错误失败：{e}"))?;
                if error["kind"] != "incompatible_backend" {
                    return Err(format!("status JSON 错误类型不符：{error}"));
                }
                error["message"]
                    .as_str()
                    .ok_or_else(|| "status JSON 缺少 message".to_owned())?
                    .to_owned()
            } else {
                String::from_utf8_lossy(&outcome.stderr).into_owned()
            };
            let versions = format!("后台协议 {peer_version}，本前端 {frontend_version}");
            let guidance = if version_delta < 0 {
                "lattice daemon restart"
            } else {
                "请换用匹配的前端"
            };
            if !message.contains(&versions) || !message.contains(guidance) {
                return Err(format!("{label} 缺少双方协议号或操作提示：{message}"));
            }
        }

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_daemon_install_distinguishes_exec_path_and_arg_escaping_and_rejects_invalid_paths() {
    let spec = ScenarioSpec::direct_local("daemon-install-systemd-escaping");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();

    let result = (|| -> Result<(), String> {
        let rig = InstallRig::setup(&world, "escape-base", true)?;
        let root_str = world
            .root()
            .to_str()
            .ok_or_else(|| "场景临时根目录不是有效 UTF-8".to_owned())?;
        if !root_str
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.'))
        {
            return Err(format!(
                "场景临时根目录含需转义字符，无法作为无转义前缀使用：{root_str:?}"
            ));
        }

        let plain_state = world.root().join("plain-state");
        fs::create_dir_all(&plain_state).map_err(|e| e.to_string())?;
        world.set_env("XDG_STATE_HOME", plain_state.display().to_string());

        // 1a. 可执行路径目录含 `$` 与 `%`（无空白）：`$` 保持字面，`%` 写为 `%%`，无需外层引号。
        budget.check(&spec.name);
        let dollar_pct_bin_dir = world.root().join("bin-$HOME-100%p");
        fs::create_dir_all(&dollar_pct_bin_dir).map_err(|e| e.to_string())?;
        let dollar_pct_lattice = dollar_pct_bin_dir.join("lattice");
        let dollar_pct_daemon = dollar_pct_bin_dir.join("lattice-daemon");
        fs::copy(&rig.lattice_bin, &dollar_pct_lattice).map_err(|e| e.to_string())?;
        fs::copy(&rig.daemon_bin, &dollar_pct_daemon).map_err(|e| e.to_string())?;
        fs::set_permissions(&dollar_pct_lattice, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        fs::set_permissions(&dollar_pct_daemon, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;

        let out_unquoted = run_binary(
            &world,
            &dollar_pct_lattice,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "可执行路径含 $ 与 %（无空格）时执行 lattice daemon install",
            &out_unquoted,
        );
        assert_exit_code(&out_unquoted, 1).map_err(|e| e.to_string())?;
        // 假 systemctl 不会真正启动 unit，因此刚写入 unit 的状态根上没有后台在监听。
        assert_stderr_contains(
            &out_unquoted,
            &format!(
                "刚写入 unit 的状态根 {} 上没有后台在监听",
                plain_state.display()
            ),
        )
        .map_err(|e| e.to_string())?;
        let expected_unquoted_unit = format!(
            "[Unit]\n\
StartLimitIntervalSec=120\n\
StartLimitBurst=5\n\
\n\
[Service]\n\
Type=notify\n\
ExecStart={root_str}/bin-$HOME-100%%p/lattice-daemon --state-root {root_str}/plain-state --drain-timeout 60s\n\
TimeoutStopSec=90s\n\
NotifyAccess=main\n\
Restart=on-failure\n\
RestartSec=5\n\
RestartPreventExitStatus=2 3 4 SIGKILL\n\
\n\
[Install]\n\
WantedBy=default.target\n"
        );
        let actual_unquoted_unit =
            fs::read_to_string(rig.unit_path()).map_err(|e| e.to_string())?;
        if actual_unquoted_unit != expected_unquoted_unit {
            return Err(format!(
                "可执行路径（含 $ 与 %）的 unit 不符合手写预期：\n实际：\n{actual_unquoted_unit}\n预期：\n{expected_unquoted_unit}"
            ));
        }

        // 1b. 可执行路径目录含空格、`$` 与 `%`：整体加双引号，`$` 保持字面，`%` 写为 `%%`。
        budget.check(&spec.name);
        rig.clear_systemctl_log();
        let space_bin_dir = world.root().join("bin $HOME 100%p");
        fs::create_dir_all(&space_bin_dir).map_err(|e| e.to_string())?;
        let space_lattice = space_bin_dir.join("lattice");
        let space_daemon = space_bin_dir.join("lattice-daemon");
        fs::copy(&rig.lattice_bin, &space_lattice).map_err(|e| e.to_string())?;
        fs::copy(&rig.daemon_bin, &space_daemon).map_err(|e| e.to_string())?;
        fs::set_permissions(&space_lattice, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        fs::set_permissions(&space_daemon, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;

        let out_space = run_binary(
            &world,
            &space_lattice,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "可执行路径含空格、$ 与 % 时执行 lattice daemon install",
            &out_space,
        );
        assert_exit_code(&out_space, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(
            &out_space,
            &format!(
                "刚写入 unit 的状态根 {} 上没有后台在监听",
                plain_state.display()
            ),
        )
        .map_err(|e| e.to_string())?;
        let expected_space_unit = format!(
            "[Unit]\n\
StartLimitIntervalSec=120\n\
StartLimitBurst=5\n\
\n\
[Service]\n\
Type=notify\n\
ExecStart=\"{root_str}/bin $HOME 100%%p/lattice-daemon\" --state-root {root_str}/plain-state --drain-timeout 60s\n\
TimeoutStopSec=90s\n\
NotifyAccess=main\n\
Restart=on-failure\n\
RestartSec=5\n\
RestartPreventExitStatus=2 3 4 SIGKILL\n\
\n\
[Install]\n\
WantedBy=default.target\n"
        );
        let actual_space_unit = fs::read_to_string(rig.unit_path()).map_err(|e| e.to_string())?;
        if actual_space_unit != expected_space_unit {
            return Err(format!(
                "可执行路径（含空格、$ 与 %）的 unit 不符合手写预期：\n实际：\n{actual_space_unit}\n预期：\n{expected_space_unit}"
            ));
        }

        // 2. 可执行路径目录含单引号、双引号、反斜杠或制表符：写 unit 前以 2 退出，无副作用。
        for (idx, (label, forbidden_dir_name)) in [
            ("单引号", "reject-single-'quote'"),
            ("双引号", "reject-double-\"quote\""),
            ("反斜杠", "reject-back-\\slash"),
            ("制表符", "reject-tab-\there"),
        ]
        .into_iter()
        .enumerate()
        {
            budget.check(&spec.name);
            let bad_bin_dir = world.root().join(forbidden_dir_name);
            fs::create_dir_all(&bad_bin_dir).map_err(|e| format!("{label}: {e}"))?;
            let bad_lattice = bad_bin_dir.join("lattice");
            let bad_daemon = bad_bin_dir.join("lattice-daemon");
            fs::copy(&rig.lattice_bin, &bad_lattice).map_err(|e| format!("{label}: {e}"))?;
            fs::copy(&rig.daemon_bin, &bad_daemon).map_err(|e| format!("{label}: {e}"))?;
            fs::set_permissions(&bad_lattice, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("{label}: {e}"))?;
            fs::set_permissions(&bad_daemon, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("{label}: {e}"))?;

            let isolated_cfg = world.root().join(format!("reject-exec-cfg-{idx}"));
            world.set_env("XDG_CONFIG_HOME", isolated_cfg.display().to_string());
            rig.clear_systemctl_log();

            let bad_exec_out = run_binary(
                &world,
                &bad_lattice,
                &["daemon", "install"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("可执行路径含{label}时拒绝 install"), &bad_exec_out);
            assert_exit_code(&bad_exec_out, 2).map_err(|e| format!("{label}: {e}"))?;
            if isolated_cfg.join("systemd/user/lattice.service").exists() {
                return Err(format!("可执行路径含{label}时不应写出 unit 文件"));
            }
            if !rig.systemctl_calls().is_empty() {
                return Err(format!(
                    "可执行路径含{label}时不应调用 systemctl：{:?}",
                    rig.systemctl_calls()
                ));
            }
        }

        // 3. 状态根参数含空格、双引号、单引号、反斜杠、制表符、`%` 与 `$`（可执行路径保持普通）：按参数规则转义。
        budget.check(&spec.name);
        let state_arg_cfg = world.root().join("state-arg-xdg-config");
        let special_state_root = world
            .root()
            .join("state dir \"quote\" 'single' \\back\ttab %i $USER");
        fs::create_dir_all(&special_state_root).map_err(|e| e.to_string())?;
        world.set_env("XDG_CONFIG_HOME", state_arg_cfg.display().to_string());
        world.set_env("XDG_STATE_HOME", special_state_root.display().to_string());
        rig.clear_systemctl_log();

        let state_arg_out = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "状态根含特殊字符（普通可执行路径）时执行 lattice daemon install",
            &state_arg_out,
        );
        assert_exit_code(&state_arg_out, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(
            &state_arg_out,
            &format!(
                "刚写入 unit 的状态根 {} 上没有后台在监听",
                special_state_root.display()
            ),
        )
        .map_err(|e| e.to_string())?;
        let expected_state_arg_unit = format!(
            "[Unit]\n\
StartLimitIntervalSec=120\n\
StartLimitBurst=5\n\
\n\
[Service]\n\
Type=notify\n\
ExecStart={root_str}/escape-base/install-bin/lattice-daemon --state-root \"{root_str}/state dir \\\"quote\\\" 'single' \\\\back\\ttab %%i $$USER\" --drain-timeout 60s\n\
TimeoutStopSec=90s\n\
NotifyAccess=main\n\
Restart=on-failure\n\
RestartSec=5\n\
RestartPreventExitStatus=2 3 4 SIGKILL\n\
\n\
[Install]\n\
WantedBy=default.target\n"
        );
        let actual_state_arg_unit =
            fs::read_to_string(state_arg_cfg.join("systemd/user/lattice.service"))
                .map_err(|e| e.to_string())?;
        if actual_state_arg_unit != expected_state_arg_unit {
            return Err(format!(
                "状态根参数转义的 unit 不符合手写预期：\n实际：\n{actual_state_arg_unit}\n预期：\n{expected_state_arg_unit}"
            ));
        }

        // 4. 含换行符的状态根路径无法写入 systemd unit：退出 2，不写 unit，不调用 systemctl。
        budget.check(&spec.name);
        let newline_config_home = world.root().join("newline-xdg-config");
        world.set_env("XDG_CONFIG_HOME", newline_config_home.display().to_string());
        world.set_env(
            "XDG_STATE_HOME",
            world.root().join("bad\nstate").display().to_string(),
        );
        rig.clear_systemctl_log();
        let bad_out = rig.run_lattice(
            &world,
            &["daemon", "install"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command("状态根含换行符时拒绝写出 unit", &bad_out);
        assert_exit_code(&bad_out, 2).map_err(|e| e.to_string())?;
        if newline_config_home
            .join("systemd/user/lattice.service")
            .exists()
        {
            return Err("路径含换行符时不应写出 unit 文件".into());
        }
        if !rig.systemctl_calls().is_empty() {
            return Err(format!(
                "路径含换行符时不应调用 systemctl：{:?}",
                rig.systemctl_calls()
            ));
        }

        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[derive(Clone, Copy, Debug)]
enum StoreKind {
    Missing,
    V10,
    Newer,
    Current,
}

fn dir_entry_names(dir: &Path) -> Result<BTreeSet<OsString>, String> {
    fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name())
                .map_err(|e| e.to_string())
        })
        .collect()
}

fn assert_full_output(actual: &[u8], expected: &str, stream: &str) -> Result<(), String> {
    let actual = std::str::from_utf8(actual).map_err(|e| format!("{stream} 不是 UTF-8：{e}"))?;
    if actual != expected {
        return Err(format!(
            "{stream} 全文不符：期望 {expected:?}，实际 {actual:?}"
        ));
    }
    Ok(())
}

fn check_daemon_store_preflight(kind: StoreKind) {
    let spec = ScenarioSpec::direct_local(match kind {
        StoreKind::Missing => "daemon-store-missing",
        StoreKind::V10 => "daemon-store-v10",
        StoreKind::Newer => "daemon-store-newer",
        StoreKind::Current => "daemon-store-current",
    });
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
    let budget = world.budget(&spec);
    let mut evidence =
        ScenarioEvidence::new(&world, &spec.name, [FAKE_API_KEY.to_owned()]).unwrap();
    let result = (|| -> Result<(), String> {
        let rig = InstallRig::setup(&world, "store-preflight", true)?;
        let (_, daemon_version) = read_build_versions(&rig, &world, &budget, &mut evidence)?;
        let supported = daemon_version.store_format.expect("后台已声明会话库格式");
        let store_path = world.session_store_dir().join("lattice.redb");
        let format_version = match kind {
            StoreKind::Missing => None,
            StoreKind::V10 => Some(10),
            StoreKind::Newer => Some(supported.checked_add(1).ok_or("后台格式版本已达上限")?),
            StoreKind::Current => Some(supported),
        };
        match kind {
            StoreKind::V10 | StoreKind::Newer => {
                support::write_meta_only_store(&store_path, format_version.unwrap())?;
            }
            StoreKind::Current => {
                let fixture = ProviderFixture::chat_completions("reader");
                world
                    .write_agent_profile("reader", &fixture.model_ref().map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
                world.init_git_project().map_err(|e| e.to_string())?;
            }
            StoreKind::Missing => {}
        }
        world
            .start_daemon()
            .map_err(|e| format!("启动场景后台失败：{e}"))?;
        if matches!(kind, StoreKind::Current) {
            let mut provider =
                FakeLlmServer::start(SseScript::plain("answer")).map_err(|e| e.to_string())?;
            world
                .wire_provider(
                    ProviderFixture::chat_completions("reader"),
                    &provider,
                    FAKE_API_KEY,
                )
                .map_err(|e| e.to_string())?;
            let driver = LatticeDriver::from_env().map_err(|e| e.to_string())?;
            let send = SessionSendDriver::new(&driver, &world, &spec, "reader");
            let turn = send
                .send("写入当前格式的会话库")
                .map_err(|e| e.to_string())?;
            evidence.record_command("经 CLI 写入当前格式的会话库", &turn.command);
            support::assert_clean_send(&turn).map_err(|e| e.to_string())?;
            assert_exit_code(&turn.command, 0).map_err(|e| e.to_string())?;
            if !turn.has_completed() || !store_path.is_file() {
                return Err("当前格式场景应完成一轮会话并生成会话库".into());
            }
            let captures = provider.captured_requests();
            let request_count = captures.len();
            evidence.record_captures(captures);
            provider
                .shutdown(budget.cap_timeout(spec.step_timeout()))
                .map_err(|e| e.to_string())?;
            if request_count != 1 {
                return Err(format!(
                    "当前格式场景应只请求一次 provider，实际 {request_count} 次"
                ));
            }
            // 释放写句柄，让格式查询与只读快照都从磁盘读取。
            world
                .restart_daemon()
                .map_err(|e| format!("重启场景后台失败：{e}"))?;
        }
        if !rig.systemctl_calls().is_empty() {
            return Err("准备会话库不应调用 systemctl".into());
        }
        let before_db = match format_version {
            None => {
                if store_path.exists() {
                    return Err("缺库场景不应已有会话库".into());
                }
                None
            }
            Some(version) => {
                let snapshot = support::snapshot_redb_meta(&store_path)?;
                if matches!(kind, StoreKind::V10 | StoreKind::Newer)
                    && (snapshot.0 != ["meta"] || snapshot.1.len() != 2)
                {
                    return Err(format!("元信息库应只有 meta 表与两条记录：{snapshot:?}"));
                }
                let mut expected_version = version.to_be_bytes().to_vec();
                expected_version.extend_from_slice(version.to_string().as_bytes());
                if !snapshot.0.iter().any(|table| table == "meta")
                    || !snapshot.1.iter().any(|(key, value)| {
                        key == "store_format_version" && value == &expected_version
                    })
                {
                    return Err(format!("库快照缺少版本 {version} 的元信息：{snapshot:?}"));
                }
                Some(snapshot)
            }
        };
        let before_entries = dir_entry_names(world.session_store_dir())?;
        let expected_stderr = match kind {
            StoreKind::Missing => String::new(),
            StoreKind::V10 => format!(
                "错误：会话库格式过旧，无法升级\n会话库保持原样，但当前版本的 LATTICE 无法读取已有会话\n若要开始使用新的会话库，请将 {} 重命名或移到其他位置\n新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除\n下次新建会话时，LATTICE 会自动创建新的会话库\n",
                store_path.display()
            ),
            StoreKind::Newer => {
                "错误：会话库来自较新版本的 LATTICE，无法使用\n请安装最新版本的 LATTICE\n"
                    .to_owned()
            }
            StoreKind::Current => String::new(),
        };
        for args in [
            vec!["daemon", "restart"],
            vec!["daemon", "restart", "--upgrade-store"],
            vec!["daemon", "install"],
            vec!["daemon", "install", "--upgrade-store"],
        ] {
            rig.clear_systemctl_log();
            let out = rig.run_lattice(&world, &args, budget.cap_timeout(spec.step_timeout()))?;
            evidence.record_command(format!("核对库格式：{args:?}"), &out);
            let exit_code = match kind {
                StoreKind::Missing | StoreKind::Current => 0,
                StoreKind::V10 | StoreKind::Newer => 1,
            };
            assert_exit_code(&out, exit_code).map_err(|e| e.to_string())?;
            let (expected_stdout, expected_calls) = if args[1] == "restart" {
                (
                    "已重启服务 lattice.service\n".to_owned(),
                    vec!["--user|restart|lattice.service".to_owned()],
                )
            } else {
                (
                    format!(
                        "已写入 unit 文件：{}\n已启用并启动服务 lattice.service\n",
                        rig.unit_path().display()
                    ),
                    vec![
                        "--user|daemon-reload".to_owned(),
                        format!("--user|enable|{}", rig.unit_path().display()),
                        "--user|restart|lattice.service".to_owned(),
                    ],
                )
            };
            assert_full_output(&out.stdout, &expected_stdout, "stdout")?;
            assert_full_output(&out.stderr, &expected_stderr, "stderr")?;
            let calls = rig.systemctl_calls();
            if calls != expected_calls {
                return Err(format!(
                    "systemctl 调用不符：期望 {expected_calls:?}，实际 {calls:?}"
                ));
            }
            if let Some(before) = &before_db {
                let after = support::snapshot_redb_meta(&store_path)?;
                if &after != before {
                    return Err(format!(
                        "{kind:?} 库的表或元信息被改动：执行前 {before:?}，执行后 {after:?}"
                    ));
                }
            } else if store_path.exists() {
                return Err("库不存在时不得创建会话库".into());
            }
            let after_entries = dir_entry_names(world.session_store_dir())?;
            if after_entries != before_entries {
                return Err(format!(
                    "库目录文件名集合被改动：执行前 {before_entries:?}，执行后 {after_entries:?}"
                ));
            }
        }
        if matches!(kind, StoreKind::V10 | StoreKind::Newer) {
            let human = rig.run_lattice(
                &world,
                &["session", "list"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("{kind:?} 会话查询的人类可读提示"), &human);
            assert_exit_code(&human, 1).map_err(|e| e.to_string())?;
            assert_stderr_contains(&human, "unsupported_version").map_err(|e| e.to_string())?;
            let hint = match kind {
                StoreKind::V10 => "提示：会话库格式过旧，请执行 `lattice daemon restart`",
                StoreKind::Newer => "提示：会话库来自较新版本的 LATTICE，请安装最新版本的 LATTICE",
                _ => unreachable!(),
            };
            assert_stderr_has_line(&human, hint)?;
            let json = rig.run_lattice(
                &world,
                &["--json", "session", "list"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("{kind:?} 会话查询的 JSON 错误保持不变"), &json);
            assert_exit_code(&json, 1).map_err(|e| e.to_string())?;
            assert_full_output(&json.stderr, "", "JSON stderr")?;
            let value: serde_json::Value =
                serde_json::from_slice(&json.stdout).map_err(|e| e.to_string())?;
            if value["kind"] != "store_unavailable"
                || value["store"]["type"] != "unsupported_version"
                || value["type"] != "error"
            {
                return Err(format!("JSON 错误形状不符：{value}"));
            }
            let after = support::snapshot_redb_meta(&store_path)?;
            if Some(&after) != before_db.as_ref() {
                return Err(format!("拒绝 {kind:?} 会话查询后库快照被改动：{after:?}"));
            }
        }
        world
            .stop_daemon()
            .map_err(|e| format!("停止场景后台失败：{e:?}"))?;
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_daemon_store_preflight_not_initialized() {
    check_daemon_store_preflight(StoreKind::Missing);
}

#[test]
fn fast_daemon_store_preflight_v10() {
    check_daemon_store_preflight(StoreKind::V10);
}

#[test]
fn fast_daemon_store_preflight_newer() {
    check_daemon_store_preflight(StoreKind::Newer);
}

#[test]
fn fast_daemon_store_preflight_current() {
    check_daemon_store_preflight(StoreKind::Current);
}

fn check_daemon_store_upgrade_fixture(from_version: u32) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../lattice-session/tests/fixtures/store-format/v{from_version}.redb"
    ));

    for action in ["restart", "install"] {
        let spec =
            ScenarioSpec::direct_local(format!("daemon-store-upgrade-v{from_version}-{action}"));
        let world = ScenarioWorld::new(&spec.name).expect("创建场景世界失败");
        let budget = world.budget(&spec);
        let mut evidence =
            ScenarioEvidence::new(&world, &spec.name, [FAKE_API_KEY.to_owned()]).unwrap();
        let result = (|| -> Result<(), String> {
            let rig = InstallRig::setup(&world, &format!("store-upgrade-v{from_version}"), true)?;
            let (_, daemon_version) = read_build_versions(&rig, &world, &budget, &mut evidence)?;
            let supported = daemon_version.store_format.expect("后台已声明会话库格式");
            if supported < 14 {
                return Err(format!("预期后台支持格式版本 >= 14，实际为 {supported}"));
            }
            let store_dir = world.session_store_dir();
            let store_path = store_dir.join("lattice.redb");
            let backup_path = store_dir.join(format!("lattice.redb.v{from_version}.bak"));
            let old_backup_v10 = store_dir.join("lattice.redb.v10.bak");
            fs::create_dir_all(store_dir).map_err(|e| e.to_string())?;
            fs::set_permissions(store_dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
            fs::copy(&fixture, &store_path).map_err(|e| e.to_string())?;
            fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            fs::write(&old_backup_v10, b"older-v10-backup").map_err(|e| e.to_string())?;
            fs::set_permissions(&old_backup_v10, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            let before_db = support::snapshot_redb_meta(&store_path)?;
            let version_row = |version: u32| {
                let mut value = version.to_be_bytes().to_vec();
                value.extend_from_slice(version.to_string().as_bytes());
                ("store_format_version".to_owned(), value)
            };
            if !before_db.1.contains(&version_row(from_version)) {
                return Err(format!("升级前夹具必须为 v{from_version}"));
            }

            world
                .start_daemon()
                .map_err(|e| format!("启动场景后台失败：{e}"))?;

            // 1. 升级前直接查会话应报 unsupported_version 并提示执行 `lattice daemon restart`。
            let pre_list = rig.run_lattice(
                &world,
                &["session", "list"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command("升级前查询会话列表", &pre_list);
            assert_exit_code(&pre_list, 1).map_err(|e| e.to_string())?;
            assert_stderr_contains(&pre_list, "unsupported_version").map_err(|e| e.to_string())?;
            assert_stderr_has_line(
                &pre_list,
                "提示：会话库格式过旧，请执行 `lattice daemon restart`",
            )?;

            // 2. 非终端不带 `--upgrade-store` 时拒绝自动转换，不动库与旧副本。
            rig.clear_systemctl_log();
            let without_flag = rig.run_lattice(
                &world,
                &["daemon", action],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(
                format!("非终端不带 --upgrade-store 执行 {action}"),
                &without_flag,
            );
            assert_exit_code(&without_flag, 1).map_err(|e| e.to_string())?;
            let base_stdout = if action == "restart" {
                "已重启服务 lattice.service\n".to_owned()
            } else {
                format!(
                    "已写入 unit 文件：{}\n已启用并启动服务 lattice.service\n",
                    rig.unit_path().display()
                )
            };
            assert_full_output(&without_flag.stdout, &base_stdout, "stdout")?;
            let expected_no_flag_stderr = format!(
                "会话库需要从版本 {from_version} 升级到版本 {supported}\n\
                 升级前的副本将保存到：{}\n\
                 升级成功后将删除以下旧副本：\n  {}\n\
                 命令不在终端中运行，会话库未升级，升级前无法使用会话\n\
                 若要升级，请加上 `--upgrade-store` 重新执行命令\n",
                backup_path.display(),
                old_backup_v10.display(),
            );
            assert_full_output(&without_flag.stderr, &expected_no_flag_stderr, "stderr")?;
            if support::snapshot_redb_meta(&store_path)? != before_db {
                return Err("未确认升级时不得改动会话库".into());
            }
            if !old_backup_v10.is_file() || backup_path.exists() {
                return Err("未确认升级时不得写新副本或删旧副本".into());
            }

            // 3. 目录中已有同名副本文件时拒绝升级，不覆盖已有文件。
            fs::write(&backup_path, b"pre-existing-collision").map_err(|e| e.to_string())?;
            rig.clear_systemctl_log();
            let collision = rig.run_lattice(
                &world,
                &["daemon", action, "--upgrade-store"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(
                format!("同名副本存在时执行 {action} --upgrade-store"),
                &collision,
            );
            assert_exit_code(&collision, 1).map_err(|e| e.to_string())?;
            assert_full_output(&collision.stdout, &base_stdout, "stdout")?;
            let expected_collision_stderr = format!(
                "错误：已存在同名文件，无法保存升级前的副本\n\
                 会话库未升级，升级前无法使用会话\n\
                 若要升级，请将 {} 移到其他目录，然后加上 `--upgrade-store` 重新执行命令\n",
                backup_path.display(),
            );
            assert_full_output(&collision.stderr, &expected_collision_stderr, "stderr")?;
            if fs::read(&backup_path).map_err(|e| e.to_string())? != b"pre-existing-collision" {
                return Err("同名副本文件不得被覆盖".into());
            }
            fs::remove_file(&backup_path).map_err(|e| e.to_string())?;

            // 4. 移走同名文件后执行 `--upgrade-store`：完成真实升级、留存原版本副本并清理 v10 旧副本。
            // 注：步骤 1 的 `session list` 会触发 `SessionStore::open` 打开再关闭 redb，可能刷新
            // redb 内部头字节，因此逐字节核对以升级执行前磁盘上的库文件为准，同时核对副本元数据快照。
            let bytes_before_upgrade = fs::read(&store_path).map_err(|e| e.to_string())?;
            rig.clear_systemctl_log();
            let upgraded = rig.run_lattice(
                &world,
                &["daemon", action, "--upgrade-store"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(format!("执行 {action} --upgrade-store 完成升级"), &upgraded);
            assert_exit_code(&upgraded, 0).map_err(|e| e.to_string())?;
            let expected_upgraded_stdout = format!(
                "{base_stdout}\
                 会话库已从版本 {from_version} 升级到版本 {supported}\n\
                 升级前的副本已保存到：{}\n\
                 已删除以下旧副本：\n  {}\n",
                backup_path.display(),
                old_backup_v10.display(),
            );
            assert_full_output(&upgraded.stdout, &expected_upgraded_stdout, "stdout")?;
            assert_full_output(&upgraded.stderr, "", "stderr")?;
            if fs::read(&backup_path).map_err(|e| e.to_string())? != bytes_before_upgrade {
                return Err(format!(
                    "保存的 v{from_version} 副本内容必须与升级前库文件逐字节一致"
                ));
            }
            if support::snapshot_redb_meta(&backup_path)? != before_db {
                return Err(format!(
                    "保存的 v{from_version} 副本表结构与元信息必须与升级前夹具一致"
                ));
            }
            if old_backup_v10.exists() {
                return Err("升级成功后必须自动删除更早版本的旧副本".into());
            }

            // 5. 升级后再次执行命令应幂等成功，且真实会话、树节点、轮次与图片记录完整保留。
            let idempotent = rig.run_lattice(
                &world,
                &["daemon", action, "--upgrade-store"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command(
                format!("升级后重复执行 {action} --upgrade-store"),
                &idempotent,
            );
            assert_exit_code(&idempotent, 0).map_err(|e| e.to_string())?;
            assert_full_output(&idempotent.stdout, &base_stdout, "stdout")?;
            assert_full_output(&idempotent.stderr, "", "stderr")?;

            let list = rig.run_lattice(
                &world,
                &["--json", "session", "list"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command("升级后查询会话列表", &list);
            assert_exit_code(&list, 0).map_err(|e| e.to_string())?;
            let rows: serde_json::Value =
                serde_json::from_slice(&list.stdout).map_err(|e| e.to_string())?;
            let mut ids: Vec<_> = rows
                .as_array()
                .ok_or("session list 必须返回 JSON 数组")?
                .iter()
                .filter_map(|row| row["session_id"].as_str().map(str::to_owned))
                .collect();
            ids.sort();
            if ids
                != vec![
                    "00000000000000000000000000000001".to_owned(),
                    "00000000000000000000000000000002".to_owned(),
                ]
            {
                return Err(format!("升级后保留的会话列表不符：{ids:?}"));
            }

            let log = rig.run_lattice(
                &world,
                &[
                    "--json",
                    "session",
                    "log",
                    "00000000000000000000000000000001",
                ],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command("升级后查询含图会话日志", &log);
            assert_exit_code(&log, 0).map_err(|e| e.to_string())?;
            let log_json: serde_json::Value =
                serde_json::from_slice(&log.stdout).map_err(|e| e.to_string())?;
            let node_count = log_json["nodes"]
                .as_array()
                .ok_or("session log 缺少 nodes 数组")?
                .len();
            if node_count != 7 {
                return Err(format!("预期保留 7 个会话树节点，实际 {node_count}"));
            }

            let inspect = rig.run_lattice(
                &world,
                &["session", "inspect", "00000000000000000000000000000001"],
                budget.cap_timeout(spec.step_timeout()),
            )?;
            evidence.record_command("升级后检查含图会话上下文", &inspect);
            assert_exit_code(&inspect, 0).map_err(|e| e.to_string())?;
            let inspect_text = std::str::from_utf8(&inspect.stdout).map_err(|e| e.to_string())?;
            for expected in [
                "有效图片：2 张（31 字节）",
                "png:17:0d681c52c258a79c544d8e6b3f5ab68668c233cf2cc4bcddc993938069423332",
                "jpeg:14:8bf0daf315b1b72b5a117b82d328485cd4c1ae7ccfec3c61613a88f0f51b03f7",
            ] {
                if !inspect_text.contains(expected) {
                    return Err(format!(
                        "升级后含图会话上下文缺少预期图片记录 {expected}：{inspect_text}"
                    ));
                }
            }

            for tid in [
                "00000000-0000-4000-8000-000000000001",
                "00000000-0000-4000-8000-000000000002",
            ] {
                let detail = rig.run_lattice(
                    &world,
                    &["--json", "session", "turn", tid],
                    budget.cap_timeout(spec.step_timeout()),
                )?;
                evidence.record_command(format!("查询历史轮次 {tid}"), &detail);
                assert_exit_code(&detail, 0).map_err(|e| e.to_string())?;
                let turn: serde_json::Value =
                    serde_json::from_slice(&detail.stdout).map_err(|e| e.to_string())?;
                if turn["summary"]["outcome"] != "completed" || !turn["summary"]["notice"].is_null()
                {
                    return Err(format!("旧轮次应保持完成且无 notice：{turn}"));
                }
                let attempts = turn["steps"]
                    .as_array()
                    .ok_or("历史轮次必须有步骤数组")?
                    .iter()
                    .flat_map(|step| step["attempts"].as_array().into_iter().flatten())
                    .collect::<Vec<_>>();
                if attempts.is_empty() {
                    return Err("历史轮次必须有已完成尝试".into());
                }
                for attempt in attempts {
                    for end in [&attempt["end"], &attempt["progress"]["end"]] {
                        if end["end"] != "completed" {
                            return Err(format!("历史完成尝试结局不符：{attempt}"));
                        }
                        if from_version == 11 {
                            if end.get("finish_reason") != Some(&serde_json::Value::Null) {
                                return Err(format!(
                                    "v11 历史完成尝试应显式保留 finish_reason: null：{attempt}"
                                ));
                            }
                        } else if !end
                            .get("finish_reason")
                            .is_some_and(serde_json::Value::is_object)
                        {
                            return Err(format!(
                                "v{from_version} 历史完成尝试应保留 finish_reason 对象：{attempt}"
                            ));
                        }
                    }
                }
            }

            // 重启后台再验证快照含 blob_meta 表且版本头为 supported。
            world
                .restart_daemon()
                .map_err(|e| format!("升级后重启后台失败：{e}"))?;
            let after_db = support::snapshot_redb_meta(&store_path)?;
            if !after_db.0.iter().any(|t| t == "blob_meta") {
                return Err(format!("升级后会话库缺少 blob_meta 表：{:?}", after_db.0));
            }
            if !after_db.1.contains(&version_row(supported)) {
                return Err(format!(
                    "升级后元信息版本未更新为 {supported}：{:?}",
                    after_db.1
                ));
            }
            if from_version == 13 && action == "restart" {
                world
                    .write_agent_profile("upgrade", "local/upgrade")
                    .map_err(|e| e.to_string())?;
                let server =
                    support::wire_fake_llm(&world, "upgrade", SseScript::plain("升级后新回复"));
                let driver = LatticeDriver::from_env().map_err(|e| e.to_string())?;
                let send = lattice_system_harness::SessionSendDriver::new(
                    &driver, &world, &spec, "upgrade",
                );
                let next = send.send("升级后新会话").map_err(|e| e.to_string())?;
                evidence.record_command("升级后同库新会话", &next.command);
                if !next.command.is_clean_exit(0) || next.reply_text() != "升级后新回复" {
                    return Err(format!("升级后新轮失败：{}", next.command.summary()));
                }
                world
                    .restart_daemon()
                    .map_err(|e| format!("新会话写入后重启后台失败：{e}"))?;
                let reopened = send
                    .run_command(&[
                        "--json",
                        "session",
                        "turn",
                        next.accepted_turn_id().ok_or("新轮未被接受")?,
                    ])
                    .map_err(|e| e.to_string())?;
                evidence.record_command("重开升级库读取新轮", &reopened);
                if !reopened.is_clean_exit(0) {
                    return Err("重开升级库查询失败".into());
                }
                let saved: serde_json::Value =
                    serde_json::from_slice(&reopened.stdout).map_err(|e| e.to_string())?;
                if saved["summary"]["outcome"] != "completed" {
                    return Err(format!("重开后新轮结局错误：{saved}"));
                }
                evidence.record_captures(server.captured_requests());
            }

            world
                .stop_daemon()
                .map_err(|e| format!("停止场景后台失败：{e:?}"))?;
            Ok(())
        })();
        evidence.finish_report(result.err()).unwrap();
    }
}

#[test]
fn fast_daemon_store_upgrade_from_v11_fixture() {
    check_daemon_store_upgrade_fixture(11);
}

#[test]
fn fast_daemon_store_upgrade_from_v12_fixture() {
    check_daemon_store_upgrade_fixture(12);
}

#[test]
fn fast_daemon_store_upgrade_from_v13_fixture() {
    check_daemon_store_upgrade_fixture(13);
}

#[test]
fn fast_daemon_restart_upgrades_im_ledger_independently_of_session_store() {
    let spec = ScenarioSpec::direct_local("fast-daemon-restart-im-ledger-upgrade");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界");
    let budget = world.budget(&spec);
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, std::iter::empty::<String>())
        .expect("创建场景证据");

    world.set_env("SSL_CERT_FILE", "/nonexistent-cert");
    world.set_env("SSL_CERT_DIR", "/nonexistent-dir");

    let result: Result<(), String> = (|| {
        let rig = InstallRig::setup(&world, "restart-im-ledger", true)?;
        world
            .start_daemon()
            .map_err(|e| format!("启动场景后台失败：{e}"))?;

        // 配置 IM 平台与凭据
        let im_cfg_dir = world.home().join(".lattice/im");
        fs::create_dir_all(&im_cfg_dir).map_err(|e| format!("创建 IM 配置目录失败：{e}"))?;
        fs::set_permissions(
            world.home().join(".lattice"),
            fs::Permissions::from_mode(0o700),
        )
        .map_err(|e| e.to_string())?;
        fs::set_permissions(&im_cfg_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let escaped_ws = world
            .project_dir()
            .display()
            .to_string()
            .replace('\\', "\\\\");
        let cfg = format!(
            "[telegram]\nallowed_senders = [42]\nworkspace = \"{escaped_ws}\"\nagent = \"assistant\"\n"
        );
        let cfg_path = im_cfg_dir.join("config.toml");
        fs::write(&cfg_path, cfg).map_err(|e| e.to_string())?;
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;

        let driver = LatticeDriver::from_env().map_err(|e| e.to_string())?;
        let set_tok = driver
            .run_with_stdin(
                &world,
                &LatticeCommand {
                    args: vec!["im".into(), "auth".into(), "set".into(), "telegram".into()],
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
                b"123456:FAKE_RESTART_IM_TOKEN\n",
            )
            .map_err(|e| e.to_string())?;
        assert_exit_code(&set_tok, 0).map_err(|e| e.to_string())?;

        // 写入 v1 IM 台账并设置 0700 / 0600 权限
        let im_state_dir = world.session_store_dir().join("im");
        fs::create_dir_all(&im_state_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&im_state_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let ledger_path = im_state_dir.join("ledger");
        let backup_path = im_state_dir.join("ledger.v1.bak");
        let v1_bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "bindings": { "tg:42": "01960000000070008000000000000099" },
            "inbound": {}
        }))
        .map_err(|e| e.to_string())?;
        let write_v1 = || -> Result<(), String> {
            let _ = fs::remove_file(&backup_path);
            fs::write(&ledger_path, &v1_bytes).map_err(|e| e.to_string())?;
            fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())
        };

        // 1. 仅 IM 台账为 v1（无会话库）：`daemon restart --upgrade-store` 退出 0 并自动重挂 IM
        write_v1()?;
        rig.clear_systemctl_log();
        let out_ok = rig.run_lattice(
            &world,
            &["daemon", "restart", "--upgrade-store"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "仅 IM 台账 v1 时执行 daemon restart --upgrade-store",
            &out_ok,
        );
        assert_exit_code(&out_ok, 0).map_err(|e| e.to_string())?;
        assert_full_output(
            &out_ok.stdout,
            &format!(
                "已重启服务 lattice.service\nIM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{}\n",
                backup_path.display()
            ),
            "stdout",
        )?;
        assert_full_output(&out_ok.stderr, "", "stderr")?;
        if fs::read(&backup_path).map_err(|e| e.to_string())? != v1_bytes {
            return Err("daemon restart 应保存逐字节一致的 ledger.v1.bak".into());
        }
        let status_ok = rig.run_lattice(
            &world,
            &["daemon", "status"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        assert_exit_code(&status_ok, 0).map_err(|e| e.to_string())?;
        assert_stdout_has_line(&status_ok, "  im：已挂载")?;

        // 2. 双存储独立推进：同时放置 v10 会话库（无法升级）与 v1 IM 台账 -> 会话库报错退出 1，但 IM 台账仍完成升级并挂载
        write_v1()?;
        let store_path = world.session_store_dir().join("lattice.redb");
        support::write_meta_only_store(&store_path, 10)?;
        rig.clear_systemctl_log();
        let out_dual = rig.run_lattice(
            &world,
            &["daemon", "restart", "--upgrade-store"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        evidence.record_command(
            "会话库 v10 受阻且 IM 台账 v1 可升时执行 daemon restart --upgrade-store",
            &out_dual,
        );
        assert_exit_code(&out_dual, 1).map_err(|e| e.to_string())?;
        assert_full_output(
            &out_dual.stdout,
            &format!(
                "已重启服务 lattice.service\nIM 台账已从版本 1 升级到版本 2\n升级前的副本已保存到：{}\n",
                backup_path.display()
            ),
            "stdout",
        )?;
        assert_full_output(
            &out_dual.stderr,
            &format!(
                "错误：会话库格式过旧，无法升级\n会话库保持原样，但当前版本的 LATTICE 无法读取已有会话\n若要开始使用新的会话库，请将 {} 重命名或移到其他位置\n新名称请勿以 `.bak` 结尾，否则以后升级时可能被自动删除\n下次新建会话时，LATTICE 会自动创建新的会话库\n",
                store_path.display()
            ),
            "stderr",
        )?;
        let upgraded_ledger: serde_json::Value =
            serde_json::from_slice(&fs::read(&ledger_path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if upgraded_ledger["version"] != 2 {
            return Err(format!(
                "会话库受阻时 IM 台账仍应升级到 v2，实际：{upgraded_ledger}"
            ));
        }
        let status_dual = rig.run_lattice(
            &world,
            &["daemon", "status"],
            budget.cap_timeout(spec.step_timeout()),
        )?;
        assert_exit_code(&status_dual, 0).map_err(|e| e.to_string())?;
        assert_stdout_has_line(&status_dual, "  im：已挂载")?;

        world
            .stop_daemon()
            .map_err(|e| format!("停止场景后台失败：{e:?}"))?;
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}
