// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 启动时按终端深浅选定配色，渲染只按角色查表。

use std::io::{Read, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ratatui::style::Color;

/// 终端背景的深浅。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Theme {
    Dark,
    Light,
}

/// 代码高亮中有颜色的语法成分，取值为 `[r, g, b]`，交给 syntect 主题；其余代码用终端默认前景色。
#[derive(Debug)]
pub(crate) struct CodeColors {
    pub(crate) string: [u8; 3],
    pub(crate) constant: [u8; 3],
    pub(crate) definition: [u8; 3],
    pub(crate) comment: [u8; 3],
    pub(crate) punctuation: [u8; 3],
}

/// 一套配色的全部取值。正文（Assistant）不在表中：两套配色都用终端默认前景色。
#[derive(Debug)]
pub(crate) struct Palette {
    pub(crate) user: Color,
    pub(crate) tool_ok: Color,
    pub(crate) tool_err: Color,
    pub(crate) warn: Color,
    pub(crate) dim: Color,
    /// statusline 底色与其上的文字、运行中与取消中的 phase。
    pub(crate) status_bg: Color,
    pub(crate) status_fg: Color,
    pub(crate) status_running: Color,
    pub(crate) status_cancel: Color,
    pub(crate) comment_anchor_bg: Color,
    pub(crate) comment_card_bg: Color,
    pub(crate) comment_tag_bg: Color,
    pub(crate) comment_tag_fg: Color,
    pub(crate) code: CodeColors,
}

const fn rgb(hex: u32) -> Color {
    let [r, g, b] = channels(hex);
    Color::Rgb(r, g, b)
}

const fn channels(hex: u32) -> [u8; 3] {
    [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8]
}

#[rustfmt::skip]
pub(crate) const DARK: Palette = Palette {
    user:              rgb(0x8695e3), // iris-7
    tool_ok:           rgb(0x2ab0b0), // cyan-7
    tool_err:          rgb(0xe8736c), // signal-red-7
    warn:              rgb(0xd38926), // amber-7
    dim:               rgb(0x857f78), // warm-gray-8
    status_bg:         rgb(0x2c4267), // navy-11
    status_fg:         rgb(0xb8b3ae), // warm-gray-6
    status_running:    rgb(0xb8c4fa), // iris-5
    status_cancel:     rgb(0xf8958d), // signal-red-6
    comment_anchor_bg: rgb(0x1f254b), // iris-12
    comment_card_bg:   rgb(0x2b2825), // warm-gray-12
    comment_tag_bg:    rgb(0x5965ca), // iris-9
    comment_tag_fg:    rgb(0xf5f3ef), // cream-2
    code: CodeColors {
        string:        channels(0x68c6c6), // cyan-6
        constant:      channels(0xc1a6e3), // purple-6
        definition:    channels(0xa2b0f2), // iris-6
        comment:       channels(0xe4a65f), // amber-6
        punctuation:   channels(0xa09a94), // warm-gray-7
    },
};

#[rustfmt::skip]
pub(crate) const LIGHT: Palette = Palette {
    user:              rgb(0x4a54b2), // iris-10
    tool_ok:           rgb(0x006f6f), // cyan-10
    tool_err:          rgb(0xb21823), // signal-red-10
    warn:              rgb(0x885300), // amber-10
    dim:               rgb(0x777068), // warm-gray-9
    status_bg:         rgb(0xdee7f5), // navy-3
    status_fg:         rgb(0x665f58), // warm-gray-10
    status_running:    rgb(0x4a54b2), // iris-10
    status_cancel:     rgb(0xb21823), // signal-red-10
    comment_anchor_bg: rgb(0xdfe5fe), // iris-3
    comment_card_bg:   rgb(0xf4f3f2), // warm-gray-2
    comment_tag_bg:    rgb(0xccd5ff), // iris-4
    comment_tag_fg:    rgb(0x1f254b), // iris-12
    code: CodeColors {
        string:        channels(0x008282), // cyan-9
        constant:      channels(0x8658b4), // purple-9
        definition:    channels(0x5965ca), // iris-9
        comment:       channels(0x9f6200), // amber-9
        punctuation:   channels(0x857f78), // warm-gray-8
    },
};

static SELECTED: OnceLock<Theme> = OnceLock::new();

/// 启动时调用一次；之后的调用不改变已选定的配色。
pub(crate) fn select(theme: Theme) {
    let _ = SELECTED.set(theme);
}

/// 已选定的配色；未选定时（测试）为深色。
pub(crate) fn current() -> Theme {
    SELECTED.get().copied().unwrap_or(Theme::Dark)
}

pub(crate) fn palette() -> &'static Palette {
    match current() {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

/// 背景色查询的等待上限；终端不应答时启动只多等这么久。
const QUERY_TIMEOUT: Duration = Duration::from_millis(100);

/// 按 `LATTICE_THEME` → OSC 11 查询 → `COLORFGBG` → 深色的顺序判定。
/// 须在进入 raw 模式与开始读取终端事件之前调用：查询自己临时进入 raw 模式并在返回前复原。
pub(crate) fn detect() -> Theme {
    if let Some(theme) = std::env::var("LATTICE_THEME")
        .ok()
        .as_deref()
        .and_then(parse_name)
    {
        return theme;
    }
    if let Some(theme) = query_background() {
        return theme;
    }
    std::env::var("COLORFGBG")
        .ok()
        .as_deref()
        .and_then(parse_colorfgbg)
        .unwrap_or(Theme::Dark)
}

fn parse_name(value: &str) -> Option<Theme> {
    match value {
        "dark" => Some(Theme::Dark),
        "light" => Some(Theme::Light),
        _ => None,
    }
}

/// `COLORFGBG` 形如 `fg;bg` 或 `fg;default;bg`，取最后一段的 ANSI 色号：7 与 9–15 为浅色。
fn parse_colorfgbg(value: &str) -> Option<Theme> {
    let index: u8 = value.rsplit(';').next()?.parse().ok()?;
    match index {
        7 | 9..=15 => Some(Theme::Light),
        0..=6 | 8 => Some(Theme::Dark),
        _ => None,
    }
}

/// 发出 OSC 11 背景色查询，后接 DA1 设备属性查询。终端按顺序应答，且都会应答 DA1：
/// 读到 DA1 应答即停止等待，不支持 OSC 11 的终端不必等到超时，迟到的应答也不会落进按键事件。
fn query_background() -> Option<Theme> {
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let was_raw = crossterm::terminal::is_raw_mode_enabled().ok()?;
    if !was_raw {
        crossterm::terminal::enable_raw_mode().ok()?;
    }
    let reply = exchange(&mut tty);
    if !was_raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    parse_osc11(&reply?)
}

fn exchange(tty: &mut std::fs::File) -> Option<Vec<u8>> {
    tty.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    tty.flush().ok()?;
    let deadline = Instant::now() + QUERY_TIMEOUT;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 256];
    while !has_da1_reply(&reply) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let timeout = rustix::event::Timespec::try_from(left).ok()?;
        let mut fds = [rustix::event::PollFd::new(
            &*tty,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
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
    Some(reply)
}

/// DA1 应答形如 `ESC [ ? … c`。
fn has_da1_reply(bytes: &[u8]) -> bool {
    bytes.windows(3).enumerate().any(|(start, window)| {
        window == b"\x1b[?"
            && bytes[start + 3..]
                .iter()
                .find(|byte| !(byte.is_ascii_digit() || **byte == b';'))
                == Some(&b'c')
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
    let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    // L* = 50 对应相对亮度约 0.184。
    Some(if luminance > 0.184 {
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

fn linear(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code([r, g, b]: [u8; 3]) -> Color {
        Color::Rgb(r, g, b)
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let luminance = |color: Color| match color {
            Color::Rgb(r, g, b) => {
                let [r, g, b] = [r, g, b].map(|c| linear(f64::from(c) / 255.0));
                0.2126 * r + 0.7152 * g + 0.0722 * b
            }
            other => panic!("配色表只应含 RGB 取值，实际为 {other:?}"),
        };
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn palettes_meet_contrast_on_their_terminal_backgrounds() {
        // 每种深浅各取常见的终端背景：纯色、编辑器主题与配色资产中的参考背景。
        let cases = [
            (
                &DARK,
                [rgb(0x000000), rgb(0x1e1e1e), rgb(0x1c293e), rgb(0x282c34)],
            ),
            (
                &LIGHT,
                [rgb(0xffffff), rgb(0xfbfaf8), rgb(0xfdf6e3), rgb(0xeeeeee)],
            ),
        ];
        for (palette, backgrounds) in cases {
            for background in backgrounds {
                for (name, color, need) in [
                    ("User", palette.user, 4.5),
                    ("ToolOk", palette.tool_ok, 4.5),
                    ("ToolErr", palette.tool_err, 4.5),
                    ("Warn", palette.warn, 4.5),
                    ("DimMeta", palette.dim, 3.0),
                    ("字符串", code(palette.code.string), 3.0),
                    ("常量", code(palette.code.constant), 3.0),
                    ("定义", code(palette.code.definition), 3.0),
                    ("注释", code(palette.code.comment), 3.0),
                    ("标点", code(palette.code.punctuation), 3.0),
                ] {
                    let ratio = contrast(color, background);
                    assert!(
                        ratio >= need,
                        "{name} 在 {background:?} 上对比度 {ratio:.2} 低于 {need}"
                    );
                }
            }
            for (name, color, need) in [
                ("statusline 文字", palette.status_fg, 4.5),
                ("运行中 phase", palette.status_running, 4.5),
                ("取消中 phase", palette.status_cancel, 4.5),
            ] {
                let ratio = contrast(color, palette.status_bg);
                assert!(
                    ratio >= need,
                    "{name} 在 statusline 底色上对比度 {ratio:.2} 低于 {need}"
                );
            }
            let ratio = contrast(palette.comment_tag_fg, palette.comment_tag_bg);
            assert!(ratio >= 4.5, "COMMENT 标签文字对比度 {ratio:.2} 低于 4.5");
            let ratio = contrast(palette.dim, palette.comment_card_bg);
            assert!(ratio >= 3.0, "评论卡片上的引文对比度 {ratio:.2} 低于 3");
        }
    }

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
    fn da1_reply_ends_the_wait() {
        assert!(has_da1_reply(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;22c"));
        assert!(has_da1_reply(b"\x1b[?6c"));
        assert!(!has_da1_reply(b"\x1b]11;rgb:0/0/0\x07"));
        assert!(!has_da1_reply(b"\x1b[?62;22"));
    }

    #[test]
    fn env_values_and_colorfgbg_pick_a_theme() {
        assert_eq!(parse_name("light"), Some(Theme::Light));
        assert_eq!(parse_name("dark"), Some(Theme::Dark));
        assert_eq!(parse_name("auto"), None);
        assert_eq!(parse_colorfgbg("0;15"), Some(Theme::Light));
        assert_eq!(parse_colorfgbg("15;0"), Some(Theme::Dark));
        assert_eq!(parse_colorfgbg("12;default;7"), Some(Theme::Light));
        assert_eq!(parse_colorfgbg("7;default"), None);
        assert_eq!(parse_colorfgbg("0;16"), None);
    }
}
