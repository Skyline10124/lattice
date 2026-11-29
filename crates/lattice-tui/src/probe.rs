// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 启动时的一次终端问答：背景色（OSC 11）与 kitty keyboard protocol 支持。
//!
//! 三个查询一次发出，最后一个是 DA1。终端按顺序应答且都会应答 DA1，读到 DA1 应答即说明
//! 前面的应答都已到齐，也就不会有迟到的应答留给之后的按键读取。这段时间里读到的其他字节
//! （界面出现前提前键入的按键）一并丢弃。

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use crate::theme::Theme;

/// OSC 11 背景色查询、kitty 键盘协议标志查询、DA1 设备属性查询。
const QUERY: &[u8] = b"\x1b]11;?\x1b\\\x1b[?u\x1b[c";

/// 等待 DA1 应答的上限，与 crossterm 探测键盘协议时的等待相同；
/// 终端应答后立即结束，只有完全不应答的环境才会等满。
const TIMEOUT: Duration = Duration::from_secs(2);

/// 从应答中得出的终端能力。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Replies {
    /// OSC 11 应答给出的背景深浅；终端不支持 OSC 11 时为 `None`。
    pub(crate) background: Option<Theme>,
    /// 终端应答了 kitty 键盘协议标志查询。
    pub(crate) kitty_keyboard: bool,
}

/// 向控制终端发出查询并读取应答。调用方须已进入 raw 模式，且尚未开始读取终端事件。
pub(crate) fn query() -> Replies {
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return Replies::default();
    };
    parse(&exchange(&mut tty, TIMEOUT))
}

fn exchange(tty: &mut std::fs::File, timeout: Duration) -> Vec<u8> {
    let mut reply = Vec::new();
    if tty.write_all(QUERY).and_then(|()| tty.flush()).is_err() {
        return reply;
    }
    let deadline = Instant::now() + timeout;
    let mut chunk = [0u8; 256];
    while !has_da1_reply(&reply) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(wait) = rustix::event::Timespec::try_from(left) else {
            break;
        };
        let mut fds = [rustix::event::PollFd::new(
            &*tty,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&wait)) {
            Ok(0) => break,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
        match tty.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => reply.extend_from_slice(&chunk[..n]),
        }
    }
    reply
}

fn parse(bytes: &[u8]) -> Replies {
    Replies {
        background: parse_osc11(bytes),
        kitty_keyboard: csi_question_reply(bytes, b'u'),
    }
}

/// DA1 应答形如 `ESC [ ? … c`。
fn has_da1_reply(bytes: &[u8]) -> bool {
    csi_question_reply(bytes, b'c')
}

/// 是否含有形如 `ESC [ ? <数字与分号> <final>` 的应答。
fn csi_question_reply(bytes: &[u8], final_byte: u8) -> bool {
    bytes.windows(3).enumerate().any(|(start, window)| {
        window == b"\x1b[?"
            && bytes[start + 3..]
                .iter()
                .find(|byte| !(byte.is_ascii_digit() || **byte == b';'))
                == Some(&final_byte)
    })
}

/// 解析 `ESC ] 11 ; rgb:RRRR/GGGG/BBBB` 后接 BEL 或 `ESC \`；每个分量 1–4 位十六进制。
/// 感知亮度 L* 高于 50 时判为浅色。
fn parse_osc11(bytes: &[u8]) -> Option<Theme> {
    const PREFIX: &[u8] = b"\x1b]11;rgb:";
    let start = bytes
        .windows(PREFIX.len())
        .position(|window| window == PREFIX)?
        + PREFIX.len();
    let body = &bytes[start..];
    let end = body
        .iter()
        .position(|byte| *byte == 0x07 || *byte == 0x1b)?;
    let text = std::str::from_utf8(&body[..end]).ok()?;
    let mut channels = text.split('/').map(channel);
    let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
    if channels.next().is_some() {
        return None;
    }
    // L* = 50 对应相对亮度约 0.184。
    Some(if crate::theme::relative_luminance(r, g, b) > 0.184 {
        Theme::Light
    } else {
        Theme::Dark
    })
}

fn channel(hex: &str) -> Option<f64> {
    if hex.is_empty() || hex.len() > 4 {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let max = (1u32 << (4 * hex.len())) - 1;
    Some(f64::from(value) / f64::from(max))
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn osc11_reply_decides_by_perceived_lightness() {
        for (reply, expected) in [
            (
                &b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;22c"[..],
                Some(Theme::Light),
            ),
            (b"\x1b]11;rgb:1c1c/2929/3e3e\x07", Some(Theme::Dark)),
            (b"\x1b]11;rgb:fd/f6/e3\x07", Some(Theme::Light)),
            (b"\x1b]11;rgb:4/4/4\x07", Some(Theme::Dark)),
            (b"\x1b]11;rgb:a0a0/a0a0/a0a0\x07", Some(Theme::Light)),
            // 只有 DA1 应答：终端不支持 OSC 11。
            (b"\x1b[?62;22c", None),
            (b"\x1b]11;rgb:ffff/ffff\x07", None),
            (b"\x1b]11;rgb:ffff/ffff/ffff", None),
            (b"\x1b]11;rgb:fffff/0/0\x07", None),
        ] {
            assert_eq!(
                parse_osc11(reply),
                expected,
                "{:?}",
                String::from_utf8_lossy(reply)
            );
        }
    }

    #[test]
    fn replies_report_background_and_kitty_keyboard_and_da1_ends_the_wait() {
        // kitty 应答的结尾是 `u`，不能当作 DA1。
        assert!(!has_da1_reply(b"\x1b]11;rgb:0/0/0\x07\x1b[?1u"));
        assert!(!has_da1_reply(b"\x1b[?62;22"));
        assert!(has_da1_reply(b"\x1b[?1u\x1b[?62;22c"));
        assert_eq!(
            parse(b"typed\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?1u\x1b[?62;22c"),
            Replies {
                background: Some(Theme::Light),
                kitty_keyboard: true,
            }
        );
        assert_eq!(parse(b"\x1b[?1;2c"), Replies::default());
    }

    /// 打开一对 PTY，从端设为 raw，模拟探测运行时的控制终端。
    fn raw_pty() -> (std::fs::File, std::fs::File) {
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("打开 PTY 主端");
        grantpt(&master).expect("grantpt");
        unlockpt(&master).expect("unlockpt");
        let name = ptsname(&master, Vec::new()).expect("ptsname");
        let slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name.to_str().expect("PTY 从端路径为 UTF-8"))
            .expect("打开 PTY 从端");
        let mut termios = rustix::termios::tcgetattr(&slave).expect("读取从端 termios");
        termios.make_raw();
        rustix::termios::tcsetattr(&slave, rustix::termios::OptionalActions::Now, &termios)
            .expect("从端设为 raw");
        (std::fs::File::from(master), slave)
    }

    #[test]
    fn delayed_split_replies_are_consumed_before_input_starts() {
        let (mut master, mut slave) = raw_pty();
        let terminal = std::thread::spawn(move || {
            let mut query = vec![0u8; QUERY.len()];
            master.read_exact(&mut query).expect("读取查询");
            assert_eq!(query, QUERY);
            // 慢链路：应答 150 ms 后才到，且分两段到达。
            std::thread::sleep(Duration::from_millis(150));
            master
                .write_all(b"\x1b]11;rgb:ffff/ff")
                .expect("写入前半段应答");
            std::thread::sleep(Duration::from_millis(20));
            master
                .write_all(b"ff/ffff\x1b\\\x1b[?1u\x1b[?62;22c")
                .expect("写入后半段应答");
            master
        });
        let reply = exchange(&mut slave, TIMEOUT);
        let _master = terminal.join().expect("模拟终端线程");
        assert_eq!(
            parse(&reply),
            Replies {
                background: Some(Theme::Light),
                kitty_keyboard: true,
            }
        );
        // 应答已全部读走，之后的按键读取不会读到它们。
        let mut fds = [rustix::event::PollFd::new(
            &slave,
            rustix::event::PollFlags::IN,
        )];
        let none = rustix::event::Timespec::try_from(Duration::ZERO).expect("零超时");
        assert_eq!(
            rustix::event::poll(&mut fds, Some(&none)).expect("poll 从端"),
            0,
            "探测结束后从端不应留有未读的应答字节"
        );
    }
}
