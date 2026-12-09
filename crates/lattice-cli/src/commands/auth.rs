// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

#[cfg(test)]
use std::io::Read;
use std::{
    io::{self, IsTerminal, Write},
    os::fd::AsRawFd,
};

use clap::Subcommand;
use lattice_local::{Availability, LocalClient, RevocationStatus, StateLayout};
use zeroize::Zeroizing;

pub(super) mod login;
#[cfg(test)]
use super::secret_input::finish_secret_bytes;
use super::secret_input::{
    SecretReadError, TerminalInput, read_pipe_secret, read_secret_from_stdin, read_terminal_line,
};

const INVALID_UTF8_MESSAGE: &str = "API key input must be valid UTF-8";
const VERTEX_INVALID_UTF8_MESSAGE: &str = "OAuth client input must be valid UTF-8";

#[derive(Subcommand)]
pub enum AuthAction {
    /// 从终端或标准输入读取并保存 provider 凭据
    Set {
        /// provider 标识
        #[arg(value_name = "provider")]
        provider: String,
    },
    /// 登录 provider 账号
    Login {
        /// provider 标识
        #[arg(
            value_name = "provider",
            value_parser = crate::help::parse_login_provider
        )]
        provider: String,
    },
    /// 登出 provider 账号
    Logout {
        /// provider 标识
        #[arg(
            value_name = "provider",
            value_parser = crate::help::parse_login_provider
        )]
        provider: String,
    },
    /// 删除 provider 凭据
    Remove {
        /// provider 标识
        #[arg(value_name = "provider")]
        provider: String,
    },
    /// 查看 provider 凭据与可用性状态
    Status,
}

pub async fn run(action: AuthAction, json: bool) -> anyhow::Result<std::process::ExitCode> {
    let client = LocalClient::new(StateLayout::resolve()?);
    match action {
        AuthAction::Login { provider } => {
            client.status().await?;
            return login::run(&provider, client.auth_login(&provider).await?, json).await;
        }
        AuthAction::Logout { provider } => {
            client.status().await?;
            let revocation = client.auth_logout(&provider).await?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"type":"auth","action":"logout","provider":provider,"revocation":revocation})
                );
            } else {
                println!("{provider} logged out");
                show_revocation(&provider, revocation);
            }
        }
        AuthAction::Set { provider } => {
            let mut key = if provider == "vertex" {
                read_vertex_client()?
            } else {
                Zeroizing::new(read_key()?)
            };
            client.status().await?;
            client
                .auth_set(&provider, std::mem::take(&mut *key))
                .await?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"type":"auth","action":"set","provider":provider})
                );
            } else {
                println!("{provider} set");
            }
        }
        AuthAction::Remove { provider } => {
            client.status().await?;
            let result = client.auth_remove(&provider).await?;
            if json {
                let mut value = serde_json::json!({"type":"auth","action":"remove","provider":provider,"removed":result.removed});
                if let Some(revocation) = result.revocation {
                    value["revocation"] = serde_json::to_value(revocation)?;
                }
                println!("{value}");
            } else {
                println!(
                    "{provider} {}",
                    if result.removed { "removed" } else { "missing" }
                );
                if let Some(revocation) = result.revocation {
                    show_revocation(&provider, revocation);
                }
            }
        }
        AuthAction::Status => {
            client.status().await?;
            let status = client.auth_status().await?;
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                for row in status.providers {
                    print!("{} {}", row.provider, row.availability.status_str());
                    if let Availability::Unconfigured { requirement } = row.availability {
                        print!(" requirement={requirement}");
                    }
                    if let Some(email) = row.email {
                        print!(" email={email}");
                    }
                    if let Some(expiry) = row.expires_at {
                        print!(" expires_at={expiry}");
                    }
                    if let Some(diagnostic) = row.diagnostic {
                        print!(": {diagnostic}");
                    }
                    println!();
                }
                if let Some(error) = status.error {
                    eprintln!("{error}");
                }
            }
        }
    }
    Ok(std::process::ExitCode::SUCCESS)
}

fn revocation_message(provider: &str, status: RevocationStatus) -> &'static str {
    use RevocationStatus::*;
    match status {
        Confirmed => "Remote revocation confirmed",
        Unconfirmed if provider == "vertex" => {
            "Local tokens cleared; remote revocation unconfirmed. Revoke access in Google Account settings."
        }
        Unconfirmed => {
            "Local tokens cleared; remote revocation unconfirmed. Disconnect LATTICE in ChatGPT settings."
        }
        NotNeeded => "Remote revocation not needed",
    }
}

fn show_revocation(provider: &str, status: RevocationStatus) {
    println!("{}", revocation_message(provider, status));
}

#[cfg(test)]
pub(super) fn finish_key(bytes: Zeroizing<Vec<u8>>) -> anyhow::Result<String> {
    finish_secret_bytes(bytes, INVALID_UTF8_MESSAGE).map_err(Into::into)
}

fn read_key() -> anyhow::Result<String> {
    read_secret_from_stdin(Some("API key: "), INVALID_UTF8_MESSAGE)
        .map_err(SecretReadError::into_anyhow)
}

fn read_vertex_client() -> anyhow::Result<Zeroizing<String>> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    if !stdin.is_terminal() {
        return read_pipe_secret(&mut input, VERTEX_INVALID_UTF8_MESSAGE)
            .map(Zeroizing::new)
            .map_err(SecretReadError::into_anyhow);
    }
    let mut err = io::stderr();
    // 秘密字段关闭终端回显，读完后立即恢复回显再读取项目与区域标识。
    let mut terminal = TerminalInput::new(input.as_raw_fd())?;
    let secrets = read_vertex_secret_lines(&mut input, &mut err);
    terminal.restore()?;
    let (client_id, client_secret) = secrets?;
    let (project, location) = read_vertex_config_lines(&mut input, &mut err)?;
    Ok(encode_vertex_terminal_payload(
        &client_id,
        &client_secret,
        &project,
        &location,
    ))
}

fn read_vertex_secret_lines(
    input: &mut impl io::Read,
    err: &mut impl Write,
) -> anyhow::Result<(Zeroizing<String>, Zeroizing<String>)> {
    write!(err, "Client ID: ")?;
    err.flush()?;
    let client_id = Zeroizing::new(
        read_terminal_line(input, VERTEX_INVALID_UTF8_MESSAGE)
            .map_err(SecretReadError::into_anyhow)?,
    );
    writeln!(err)?;
    write!(err, "Client secret: ")?;
    err.flush()?;
    let client_secret = Zeroizing::new(
        read_terminal_line(input, VERTEX_INVALID_UTF8_MESSAGE)
            .map_err(SecretReadError::into_anyhow)?,
    );
    writeln!(err)?;
    Ok((client_id, client_secret))
}

fn read_vertex_config_lines(
    input: &mut impl io::Read,
    err: &mut impl Write,
) -> anyhow::Result<(String, String)> {
    write!(err, "Project ID: ")?;
    err.flush()?;
    let project = read_terminal_line(input, VERTEX_INVALID_UTF8_MESSAGE)
        .map_err(SecretReadError::into_anyhow)?
        .trim()
        .to_owned();
    write!(err, "Location [global]: ")?;
    err.flush()?;
    let raw_location = read_terminal_line(input, VERTEX_INVALID_UTF8_MESSAGE)
        .map_err(SecretReadError::into_anyhow)?;
    let trimmed = raw_location.trim();
    let location = if trimmed.is_empty() {
        "global".to_owned()
    } else {
        trimmed.to_owned()
    };
    Ok((project, location))
}

fn encode_vertex_terminal_payload(
    client_id: &str,
    client_secret: &str,
    project: &str,
    location: &str,
) -> Zeroizing<String> {
    Zeroizing::new(
        serde_json::json!({
            "client_id": client_id,
            "client_secret": client_secret,
            "project": project,
            "location": location,
        })
        .to_string(),
    )
}

#[cfg(test)]
fn read_terminal(input: &mut impl Read) -> anyhow::Result<String> {
    read_terminal_line(input, INVALID_UTF8_MESSAGE).map_err(SecretReadError::into_anyhow)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_normalization_only_strips_one_line_ending_and_checks_utf8() {
        for input in [" key ", " key \n", " key \r\n"] {
            assert_eq!(
                finish_key(Zeroizing::new(input.as_bytes().to_vec())).unwrap(),
                " key "
            );
        }
        for (input, expected) in [
            ("", ""),
            ("\n", ""),
            ("one\ntwo\n", "one\ntwo"),
            ("bad\u{85}", "bad\u{85}"),
            ("bad\0", "bad\0"),
        ] {
            assert!(finish_key(Zeroizing::new(input.as_bytes().to_vec())).unwrap() == expected);
        }
        assert!(finish_key(Zeroizing::new(vec![b'k'; 16_385])).is_ok());
        assert!(finish_key(Zeroizing::new(vec![0xff])).is_err());
    }
    #[test]
    fn terminal_line_preserves_input_for_backend_validation_and_bounds_reading() {
        assert_eq!(read_terminal(&mut "a中b\n".as_bytes()).unwrap(), "a中b");
        assert_eq!(read_terminal(&mut "a\0b\n".as_bytes()).unwrap(), "a\0b");
        let source = vec![b'k'; 32_768];
        let mut input = std::io::Cursor::new(source);
        assert_eq!(read_terminal(&mut input).unwrap().len(), 16_387);
        assert_eq!(input.position(), 16_387);
    }

    #[tokio::test]
    async fn terminal_preserves_canonical_editing_and_restores_settings_after_read() {
        let _guard = crate::test_support::signal_guard().await;
        use std::{fs::File, os::fd::FromRawFd};
        let (mut master, mut slave) = (-1, -1);
        // openpty 成功后两个描述符均由 File 独占并在测试结束时关闭。
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut master = unsafe { File::from_raw_fd(master) };
        let mut slave = unsafe { File::from_raw_fd(slave) };
        let mut original = std::mem::MaybeUninit::uninit();
        // slave 是仍存活的终端；只有系统调用成功才读取初始化结果。
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), original.as_mut_ptr()) },
            0
        );
        let original = unsafe { original.assume_init() };
        {
            let _terminal = TerminalInput::new(slave.as_raw_fd()).unwrap();
            let mut hidden = std::mem::MaybeUninit::uninit();
            // 检查实际终端，确认只有回显位发生变化。
            assert_eq!(
                unsafe { libc::tcgetattr(slave.as_raw_fd(), hidden.as_mut_ptr()) },
                0
            );
            let hidden = unsafe { hidden.assume_init() };
            assert_eq!(
                hidden.c_lflag,
                original.c_lflag & !(libc::ECHO | libc::ECHONL)
            );
            assert_eq!(hidden.c_iflag, original.c_iflag);
            assert_eq!(hidden.c_cc, original.c_cc);
            master.write_all(b"terminal-test-secrex\x7ft\n").unwrap();
            assert!(read_terminal(&mut slave).unwrap() == "terminal-test-secret");
            let mut available = 0_i32;
            // FIONREAD 只查询 master 中可读的字节量，不输出终端内容。
            assert_eq!(
                unsafe { libc::ioctl(master.as_raw_fd(), libc::FIONREAD, &mut available) },
                0
            );
            assert_eq!(available, 0);
        }
        let mut restored = std::mem::MaybeUninit::uninit();
        // 与上面的查询相同，成功后才读取 termios。
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), restored.as_mut_ptr()) },
            0
        );
        let restored = unsafe { restored.assume_init() };
        assert_eq!(restored.c_lflag, original.c_lflag);
        assert_eq!(restored.c_iflag, original.c_iflag);
        assert_eq!(restored.c_cc, original.c_cc);
    }

    #[test]
    fn terminal_signals_restore_echo_before_default_termination() {
        use std::{
            fs::File,
            os::{fd::FromRawFd, unix::process::ExitStatusExt},
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        const CHILD: &str = "LATTICE_AUTH_TERMINAL_SIGNAL_TEST";
        if let Ok(role) = std::env::var(CHILD) {
            let (signal, ignored) = role.split_once(':').unwrap();
            let signal = signal.parse::<i32>().unwrap();
            let ignored = ignored == "ignored";
            // 子进程只调整本轮要验证的信号，避免继承测试宿主的处置影响断言。
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = if ignored {
                libc::SIG_IGN
            } else {
                libc::SIG_DFL
            };
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            assert_eq!(
                unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) },
                0
            );
            let stdin = io::stdin();
            let mut input = stdin.lock();
            let _terminal = TerminalInput::new(input.as_raw_fd()).unwrap();
            if ignored {
                let mut current = std::mem::MaybeUninit::uninit();
                assert_eq!(
                    unsafe { libc::sigaction(signal, std::ptr::null(), current.as_mut_ptr()) },
                    0
                );
                assert_eq!(unsafe { current.assume_init() }.sa_sigaction, libc::SIG_IGN);
            }
            let _ = read_terminal(&mut input);
            return;
        }
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        fn settings(fd: i32) -> libc::termios {
            let mut value = std::mem::MaybeUninit::uninit();
            // fd 是本测试持有的 PTY，成功后才读取 termios。
            assert_eq!(unsafe { libc::tcgetattr(fd, value.as_mut_ptr()) }, 0);
            unsafe { value.assume_init() }
        }
        for (signal, ignored) in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP]
            .into_iter()
            .flat_map(|signal| [(signal, false), (signal, true)])
        {
            let (mut master, mut slave) = (-1, -1);
            // 成功创建的两个 PTY 描述符立即交给 File 管理。
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                },
                0
            );
            let mut master = unsafe { File::from_raw_fd(master) };
            let slave = unsafe { File::from_raw_fd(slave) };
            let original = settings(slave.as_raw_fd());
            let mut child = Child(Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "commands::auth::tests::terminal_signals_restore_echo_before_default_termination", "--nocapture"])
                .env(CHILD, format!("{signal}:{}", if ignored { "ignored" } else { "default" }))
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
            let deadline = Instant::now() + Duration::from_secs(5);
            while settings(slave.as_raw_fd()).c_lflag & libc::ECHO != 0 {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "terminal reader exited early"
                );
                assert!(
                    Instant::now() < deadline,
                    "terminal reader did not disable echo"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            // 只向本测试创建且尚未退出的子进程发送信号。
            assert_eq!(unsafe { libc::kill(child.0.id() as i32, signal) }, 0);
            if ignored {
                master.write_all(b"ignored-input\n").unwrap();
            }
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "terminal reader did not exit after signal"
                );
                std::thread::sleep(Duration::from_millis(5));
            };
            if ignored {
                assert_eq!(status.code(), Some(0));
            } else {
                assert_eq!(status.signal(), Some(signal));
            }
            let restored = settings(slave.as_raw_fd());
            assert_eq!(restored.c_lflag, original.c_lflag);
            assert_eq!(restored.c_iflag, original.c_iflag);
            assert_eq!(restored.c_cc, original.c_cc);
        }
    }

    #[test]
    fn vertex_terminal_lines_encode_client_and_project_with_global_default() {
        let mut secret_input =
            std::io::Cursor::new(b"cid-1.apps.googleusercontent.com\nGOCSPX-secret-1\n");
        let mut secret_err = Vec::new();
        let (client_id, client_secret) =
            read_vertex_secret_lines(&mut secret_input, &mut secret_err).unwrap();
        let secret_prompts = String::from_utf8(secret_err).unwrap();
        assert_eq!(secret_prompts, "Client ID: \nClient secret: \n");
        assert!(!secret_prompts.contains("GOCSPX-secret-1"));

        // Location 直接回车时默认回退 global，且自动裁剪首尾空白。
        let mut default_loc_input = std::io::Cursor::new(b"  my-gcp-proj  \n\n");
        let mut config_err = Vec::new();
        let (project, location) =
            read_vertex_config_lines(&mut default_loc_input, &mut config_err).unwrap();
        assert_eq!(
            String::from_utf8(config_err).unwrap(),
            "Project ID: Location [global]: "
        );
        let parsed: serde_json::Value = serde_json::from_str(&encode_vertex_terminal_payload(
            &client_id,
            &client_secret,
            &project,
            &location,
        ))
        .unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "client_id": "cid-1.apps.googleusercontent.com",
                "client_secret": "GOCSPX-secret-1",
                "project": "my-gcp-proj",
                "location": "global"
            })
        );

        // 显式输入区域时按输入保留。
        let mut regional_input = std::io::Cursor::new(b"my-gcp-proj\nus-central1\n");
        let mut regional_err = Vec::new();
        let (project, location) =
            read_vertex_config_lines(&mut regional_input, &mut regional_err).unwrap();
        assert_eq!(
            (project.as_str(), location.as_str()),
            ("my-gcp-proj", "us-central1")
        );
    }

    #[test]
    fn login_provider_parser_and_revocation_messages_cover_chatgpt_and_vertex() {
        assert_eq!(
            crate::help::parse_login_provider("chatgpt").unwrap(),
            "chatgpt"
        );
        assert_eq!(
            crate::help::parse_login_provider("vertex").unwrap(),
            "vertex"
        );
        let bad = crate::help::parse_login_provider("secret-provider-991").unwrap_err();
        assert_eq!(bad, "不支持的登录 provider，当前仅支持 chatgpt、vertex");
        assert!(!bad.contains("secret-provider-991"));

        assert_eq!(
            revocation_message("chatgpt", RevocationStatus::Confirmed),
            "Remote revocation confirmed"
        );
        assert_eq!(
            revocation_message("vertex", RevocationStatus::Confirmed),
            "Remote revocation confirmed"
        );
        assert_eq!(
            revocation_message("chatgpt", RevocationStatus::NotNeeded),
            "Remote revocation not needed"
        );
        assert_eq!(
            revocation_message("vertex", RevocationStatus::NotNeeded),
            "Remote revocation not needed"
        );
        assert_eq!(
            revocation_message("chatgpt", RevocationStatus::Unconfirmed),
            "Local tokens cleared; remote revocation unconfirmed. Disconnect LATTICE in ChatGPT settings."
        );
        assert_eq!(
            revocation_message("vertex", RevocationStatus::Unconfirmed),
            "Local tokens cleared; remote revocation unconfirmed. Revoke access in Google Account settings."
        );
    }
}
