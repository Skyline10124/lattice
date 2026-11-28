// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 深色与浅色两套配色及启动时的选定规则；渲染只按角色查表。

use std::sync::OnceLock;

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

/// 按 `LATTICE_THEME` → 终端应答的背景色 → `COLORFGBG` → 深色的顺序选定配色。
/// `background` 是启动探测从 OSC 11 应答得出的深浅，见 `crate::probe`。
pub(crate) fn choose(background: Option<Theme>) -> Theme {
    std::env::var("LATTICE_THEME")
        .ok()
        .as_deref()
        .and_then(parse_name)
        .or(background)
        .or_else(|| {
            std::env::var("COLORFGBG")
                .ok()
                .as_deref()
                .and_then(parse_colorfgbg)
        })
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

/// sRGB 分量（0–1）的 WCAG 相对亮度。
pub(crate) fn relative_luminance(r: f64, g: f64, b: f64) -> f64 {
    let linear = |value: f64| {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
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
                let [r, g, b] = [r, g, b].map(|c| f64::from(c) / 255.0);
                relative_luminance(r, g, b)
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
