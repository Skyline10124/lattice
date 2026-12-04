// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 面向自由文本诊断与结构化标识的确定性形状脱敏规则。
//!
//! 所有规则均避免吞噬 JSON 字符串闭合引号与合法转义序列，确保原始 JSON 文本脱敏后仍保持合法语法，
//! 并在已知值局部替换产出 `[REDACTED]` 后能完整收敛、多次执行保持幂等。

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::{REDACTED, ShapePolicy};

/// 第 1 条：URL 中的用户名与密码（`scheme://user:pass@`）。
/// 仅排除空白、URL authority 终止符（`/`、`?`、`#`）与 JSON 引号/转义符（`"`、`\`），
/// 既允许 RFC 3986 合法 userinfo 字符（含单引号 `'`），又不跨路径把普通端口与后续邮箱误判为 userinfo。
static URL_USERINFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([a-zA-Z][a-zA-Z0-9+.-]*)://[^:\s/?#"\\]+:[^@\s/?#"\\]+@"#)
        .expect("URL userinfo 正则必须合法")
});

/// 第 2a 条：显式认证头中的 `Bearer`/`Basic`/`Token` 方案与 `x-api-key`/`x-goog-api-key` 头值。
static AUTH_HEADER_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(Authorization|Proxy-Authorization)\s*:\s*(Bearer|Basic|Token)\s+(?:[A-Za-z0-9_\-.+/=]|\[REDACTED\])+",
    )
    .expect("认证头方案正则必须合法")
});

static API_KEY_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(X-Api-Key|X-Goog-Api-Key)\s*:\s*(?:[A-Za-z0-9_\-.+/=]|\[REDACTED\])+")
        .expect("API key 请求头正则必须合法")
});

/// 第 2b 条：独立的 `Bearer` 凭据（无条件脱敏紧随其后的凭据值，含 `.` 开头的值）。
static BEARER_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Bearer)\s+(?:[A-Za-z0-9_\-.+/=]|\[REDACTED\])+")
        .expect("Bearer 方案正则必须合法")
});

/// 第 2c 条：独立的 `Basic` / `Token` 凭据；过滤纯小写短英文词（含句尾句号），避免误杀
/// `token refresh`、`token response`、`token limit`、`Token expired.`、`Basic authentication` 等自然语言诊断。
static BASIC_OR_TOKEN_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Basic|Token)\s+((?:[A-Za-z0-9_\-.+/=]|\[REDACTED\])+)")
        .expect("Basic/Token 方案正则必须合法")
});

/// 第 3 条：URL 凭据类查询参数（`?api_key=...`、`&password=...` 等）。
/// 仅排除 `&`、空白、`#`、`"`、`\`，完整覆盖含 `;`、`,`、`(`、`)`、`'` 等 RFC 3986 sub-delims 的查询值，
/// 同时不在 JSON 字符串中吞掉闭合 `"` 或转义 `\`。
static QUERY_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)([?&](?:api[_-]?key|access[_-]?token|refresh[_-]?token|token|password|passwd|secret|signature|sig|auth|x[_-]?api[_-]?key))=[^&\s#"\\]+"#,
    )
    .expect("查询参数凭据正则必须合法")
});

/// 第 4 条：Telegram Bot API 路径中的凭据片段（`/bot<id>:<token>` 与 `/file/bot<id>:<token>`）。
static TELEGRAM_BOT_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(/(?:file/)?bot)\d+:((?:[A-Za-z0-9_-]|\[REDACTED\])+)")
        .expect("Telegram Bot 路径凭据正则必须合法")
});

/// 第 5 条：三段式 JWT（如 ChatGPT SIWC 的 OIDC `id_token` / `access_token`）。
static JWT_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\beyJ(?:[A-Za-z0-9_-]|\[REDACTED\]){10,}\.eyJ(?:[A-Za-z0-9_-]|\[REDACTED\]){10,}\.(?:[A-Za-z0-9_-]|\[REDACTED\]){10,}",
    )
    .expect("JWT 正则必须合法")
});

/// 第 6 条：带已知厂商前缀、长度不少于 20 个字符的密钥。
static PREFIXED_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:sk-ant-(?:[A-Za-z0-9_\-]|\[REDACTED\])+|sk-(?:[A-Za-z0-9_\-]|\[REDACTED\])+|github_pat_(?:[A-Za-z0-9_]|\[REDACTED\])+|(?:ghp|gho|ghs|ghu)_(?:[A-Za-z0-9]|\[REDACTED\])+|glpat-(?:[A-Za-z0-9_\-]|\[REDACTED\])+|AIza(?:[A-Za-z0-9_\-]|\[REDACTED\])+|(?:AKIA|ASIA)(?:[A-Z0-9]|\[REDACTED\])+|xox[baprs]-(?:[A-Za-z0-9\-]|\[REDACTED\])+)",
    )
    .expect("已知前缀密钥正则必须合法")
});

/// 第 7 条：连续 40 个以上且同时包含字母与数字的不透明串。
/// 字符集不含 `/`、`+`、`=`，以保留文件路径；结合前导 `\` 计数保护 JSON 转义序列（如 `\n`、`\uXXXX`），
/// 并单遍豁免带 `; request_id=` / `(request ID: ` 标签且不超过 128 字符上限的合法请求标识。
static OPAQUE_VALUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_-]{40,}").expect("不透明长串正则必须合法"));

pub(crate) fn apply_shapes(mut text: String, policy: ShapePolicy) -> String {
    if policy == ShapePolicy::None {
        return text;
    }

    text = URL_USERINFO
        .replace_all(&text, "${1}://[REDACTED]@")
        .into_owned();
    text = AUTH_HEADER_SCHEME
        .replace_all(&text, "${1}: ${2} [REDACTED]")
        .into_owned();
    text = API_KEY_HEADER
        .replace_all(&text, "${1}: [REDACTED]")
        .into_owned();
    text = BEARER_SCHEME
        .replace_all(&text, "${1} [REDACTED]")
        .into_owned();
    text = BASIC_OR_TOKEN_SCHEME
        .replace_all(&text, |caps: &Captures<'_>| {
            let scheme = &caps[1];
            let value = &caps[2];
            if looks_like_standalone_auth_value(value) {
                format!("{scheme} {REDACTED}")
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned();
    text = QUERY_CREDENTIAL
        .replace_all(&text, "${1}=[REDACTED]")
        .into_owned();
    text = TELEGRAM_BOT_PATH
        .replace_all(&text, |caps: &Captures<'_>| {
            if caps[2].len() >= 20 {
                format!("{}{REDACTED}", &caps[1])
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned();
    text = JWT_TOKEN.replace_all(&text, REDACTED).into_owned();
    text = PREFIXED_KEY
        .replace_all(&text, |caps: &Captures<'_>| {
            if caps[0].len() >= 20 {
                REDACTED.to_owned()
            } else {
                caps[0].to_owned()
            }
        })
        .into_owned();

    if policy == ShapePolicy::Full {
        text = redact_opaque_values(text);
    }

    text
}

fn redact_opaque_values(text: String) -> String {
    let exempt_spans = labeled_request_id_spans(&text);
    let mut span_idx = 0usize;
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let bytes = text.as_bytes();

    for mat in OPAQUE_VALUE.find_iter(&text) {
        // `\` 不属于 `[A-Za-z0-9_-]`，各匹配紧邻的前导 `\` 区间互不重叠，总计扫描严格不超过输入长度。
        let slashes = bytes[..mat.start()]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        let escape_len = if slashes % 2 == 1 {
            json_escape_body_len(mat.as_str())
        } else {
            0
        };
        let candidate_start = mat.start() + escape_len;
        let candidate_end = mat.end();
        let candidate = &text[candidate_start..candidate_end];

        while span_idx < exempt_spans.len() && exempt_spans[span_idx].1 <= candidate_start {
            span_idx += 1;
        }
        let is_exempt = span_idx < exempt_spans.len()
            && exempt_spans[span_idx].0 <= candidate_start
            && candidate_end <= exempt_spans[span_idx].1;

        if candidate.len() >= 40
            && !is_exempt
            && candidate.bytes().any(|b| b.is_ascii_alphabetic())
            && candidate.bytes().any(|b| b.is_ascii_digit())
        {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.push_str(&text[last..candidate_start]);
            buf.push_str(REDACTED);
            last = candidate_end;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&text[last..]);
            buf
        }
        None => text,
    }
}

/// 独立 `Basic`/`Token` 后的值去掉末尾句号后，只要非空且含非小写字符（含前导 `.`、大写、数字、符号
/// 或已局部替换出的 `[REDACTED]`）或长度达到 16 字节，即视为凭据；短纯小写词视为自然语言。
fn looks_like_standalone_auth_value(value: &str) -> bool {
    let core = value.trim_end_matches('.');
    !core.is_empty() && (core.len() >= 16 || !core.bytes().all(|b| b.is_ascii_lowercase()))
}

/// 当匹配前紧邻奇数个 `\` 时，跳过合法的 JSON 字母/十六进制转义体（`\b`、`\f`、`\n`、`\r`、`\t`、`\uXXXX`），
/// 避免把 `\nreq_...` 替换成非法 JSON 转义 `\[REDACTED]`。
fn json_escape_body_len(run: &str) -> usize {
    let bytes = run.as_bytes();
    match bytes.first().copied() {
        Some(b'b' | b'f' | b'n' | b'r' | b't') => 1,
        Some(b'u') if bytes.len() >= 5 && bytes[1..5].iter().all(|b| b.is_ascii_hexdigit()) => 5,
        _ => 0,
    }
}

/// 单遍正向定位 LATTICE 拼入诊断的合法请求标识区间（`; request_id=` 与 `(request ID: `），
/// 使其在跨层传递（SIWC、后台 ConfigRejection、IM）时不被第 7 条不透明串兜底误杀。
/// 对齐 `provider_request_id` 的 1..=128 字符上限（前置脱敏产出的 `[REDACTED]` 计 1 个逻辑单位），
/// 各标签扫描区间互不重叠，最坏复杂度严格 O(n)，且不豁免超长伪造串。
fn labeled_request_id_spans(text: &str) -> Vec<(usize, usize)> {
    const LABEL_SEMI: &str = "; request_id=";
    const LABEL_PAREN: &str = "(request ID: ";
    const MAX_REQUEST_ID_UNITS: usize = 128;

    let has_semi = text.contains(LABEL_SEMI);
    let has_paren = text.contains(LABEL_PAREN);
    if !has_semi && !has_paren {
        return Vec::new();
    }

    let mut starts = Vec::new();
    if has_semi {
        for (idx, _) in text.match_indices(LABEL_SEMI) {
            starts.push(idx + LABEL_SEMI.len());
        }
    }
    if has_paren {
        for (idx, _) in text.match_indices(LABEL_PAREN) {
            starts.push(idx + LABEL_PAREN.len());
        }
    }
    if has_semi && has_paren {
        starts.sort_unstable();
    }

    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    for start in starts {
        if start < cursor {
            continue;
        }
        let mut pos = start;
        let mut units = 0usize;
        while pos < bytes.len() && units < MAX_REQUEST_ID_UNITS {
            if text[pos..].starts_with(REDACTED) {
                pos += REDACTED.len();
                units += 1;
            } else if is_request_id_byte(bytes[pos]) {
                pos += 1;
                units += 1;
            } else {
                break;
            }
        }
        let terminated = pos == bytes.len()
            || (!text[pos..].starts_with(REDACTED) && !is_request_id_byte(bytes[pos]));
        if pos > start && terminated {
            spans.push((start, pos));
        }
        cursor = pos;
    }
    spans
}

fn is_request_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
}
