// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 单行空白折叠与按 Unicode 字符边界截断原语。

/// 将控制字符（含换行、回车、制表符、ESC、NUL）与连续空白折叠为单个空格，并去除首尾空白。
pub fn collapse_single_line(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !normalized.is_empty() {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    if normalized.ends_with(' ') {
        normalized.pop();
    }
    normalized
}

/// 按 Unicode 字符边界将文本截断至最多 `max_chars` 个字符；超长时保留前 `max_chars - 1` 个字符并附 `…`。
pub fn truncate_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = input.chars();
    let keep = max_chars - 1;
    let mut out = String::new();
    for _ in 0..keep {
        let Some(ch) = chars.next() else {
            return input.to_owned();
        };
        out.push(ch);
    }
    let Some(last) = chars.next() else {
        return input.to_owned();
    };
    if chars.next().is_none() {
        return input.to_owned();
    }
    let _ = last;
    out.push('…');
    out
}

/// 将文本折叠为单行并截断至最多 `max_chars` 个字符（超长以 `…` 结尾）。
pub fn bound_single_line(input: &str, max_chars: usize) -> String {
    truncate_chars(&collapse_single_line(input), max_chars)
}
