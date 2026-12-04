// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! LATTICE 统一文本脱敏与单行诊断规整原语。
//!
//! 脱敏按确定性三步执行：已知凭据单遍重叠区间并集替换 → 规则化形状正则兜底 →
//! （按需）控制字符与空白单行折叠及按 Unicode 字符上限截断。

#![forbid(unsafe_code)]

mod known;
mod normalize;
mod shapes;

use std::fmt;

use known::KnownMatcher;
pub use normalize::{bound_single_line, collapse_single_line, truncate_chars};

/// 所有被脱敏片段统一使用的占位文本。
pub const REDACTED: &str = "[REDACTED]";

/// 已知凭据参与精确替换时的最小字符长度策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownSecretPolicy {
    /// 替换全部非空已知凭据（用于 LLM、SIWC 与 IM 凭据）。
    AnyNonEmpty,
    /// 跳过 Unicode 字符数少于下限的已知凭据（用于配置与模型候选诊断，避免短词破坏错误上下文）。
    MinChars(usize),
}

/// 规则化形状正则的执行档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapePolicy {
    /// 执行全部 7 条形状规则（自由文本诊断、日志与错误正文）。
    Full,
    /// 仅执行前 6 条显式凭据规则，跳过第 7 条 40 字符不透明串兜底（如 `provider_request_id`）。
    ExplicitOnly,
    /// 仅替换已知凭据，不运行形状正则。
    None,
}

/// 持有预编译已知凭据匹配器与形状策略的脱敏器。
///
/// `Debug` 输出仅包含已知条目数量与形状策略，绝不回显任何秘密原文。
#[derive(Clone)]
pub struct Redactor {
    known: KnownMatcher,
    shape_policy: ShapePolicy,
}

impl Redactor {
    /// 构造脱敏器：先按 `known_policy` 过滤并去重已知凭据，再编译单遍重叠匹配自动机。
    pub fn new(
        known_secrets: impl IntoIterator<Item = impl AsRef<str>>,
        known_policy: KnownSecretPolicy,
        shape_policy: ShapePolicy,
    ) -> Self {
        Self {
            known: KnownMatcher::new(known_secrets, known_policy),
            shape_policy,
        }
    }

    /// 按“已知值 → 形状正则”顺序脱敏，保留原有换行与空白形态。
    pub fn redact(&self, input: &str) -> String {
        let after_known = self.known.replace_all(input);
        shapes::apply_shapes(after_known, self.shape_policy)
    }

    /// 先脱敏，再将控制字符与连续空白折叠为单个空格（不做字符长度截断）。
    pub fn redact_single_line(&self, input: &str) -> String {
        collapse_single_line(&self.redact(input))
    }

    /// 先脱敏，再折叠为单行，最后按 Unicode 字符边界截断至 `max_chars` 以内（超长以 `…` 结尾）。
    ///
    /// 严格先脱敏后截断，避免跨截断边界的凭据被截成半截后绕过匹配。
    pub fn redact_diagnostic(&self, input: &str, max_chars: usize) -> String {
        truncate_chars(&self.redact_single_line(input), max_chars)
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("known_count", &self.known.known_count())
            .field("shape_policy", &self.shape_policy)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_secrets_respect_threshold_longest_match_and_no_self_corruption() {
        // 1. AnyNonEmpty：覆盖两字符短秘密、重叠长短秘密以及会命中 `[REDACTED]` 子串的秘密。
        let redactor = Redactor::new(
            ["short", "ab", "short-extended-secret", "ACT", "RED", ""],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::None,
        );
        let debug = format!("{redactor:?}");
        assert!(
            !debug.contains("short-extended-secret") && !debug.contains("ACT"),
            "Debug 输出不得泄露任何已知凭据：{debug}"
        );
        assert!(debug.contains("known_count: 5"), "{debug}");

        let input = "url=/botshort-extended-secret/sendMessage fallback=short pair=ab tag=ACT";
        let output = redactor.redact(input);
        assert_eq!(
            output,
            "url=/bot[REDACTED]/sendMessage fallback=[REDACTED] pair=[REDACTED] tag=[REDACTED]",
            "重叠长秘密必须整段替换，且 `[REDACTED]` 不得被短秘密 `ACT`/`RED` 二次破坏"
        );

        // 2. 共享后缀与跨起点交叉重叠：覆盖全部重叠范围，且相邻独立重复保持各自替换。
        let suffix_redactor = Redactor::new(
            ["secret", "my-secret"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::None,
        );
        assert_eq!(
            suffix_redactor.redact("val=my-secret tail=secret"),
            "val=[REDACTED] tail=[REDACTED]"
        );

        let cross_overlap = Redactor::new(
            ["abcdefgh", "fghijklmnopqrs"],
            KnownSecretPolicy::MinChars(8),
            ShapePolicy::None,
        );
        assert_eq!(
            cross_overlap.redact("abcdefghijklmnopqrs"),
            "[REDACTED]",
            "跨起点重叠的已知凭据必须整体覆盖，不得残留后半段"
        );

        let short_cross_overlap = Redactor::new(
            ["test", "est-FULL-SECRET-PASSWORD"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::None,
        );
        assert_eq!(
            short_cross_overlap.redact("test-FULL-SECRET-PASSWORD"),
            "[REDACTED]"
        );

        // 内层短匹配先于外层长匹配结束（"bc" 结束于 3，"abcd" 结束于 4）。
        let nested_end_order = Redactor::new(
            ["bc", "abcd"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::None,
        );
        assert_eq!(nested_end_order.redact("abcd"), "[REDACTED]");

        // 相邻不重叠的重复秘密各自独立替换。
        let adjacent = Redactor::new(
            ["12345678"],
            KnownSecretPolicy::MinChars(8),
            ShapePolicy::None,
        );
        assert_eq!(adjacent.redact("1234567812345678"), "[REDACTED][REDACTED]");

        // 3. MinChars(8)：按 Unicode 字符数跳过不足 8 字符的短值，保留 8 字符（含中文）精确替换。
        let config_redactor = Redactor::new(
            ["", "tiny", "1234567", "12345678", "普通秘密值八个汉字"],
            KnownSecretPolicy::MinChars(8),
            ShapePolicy::None,
        );
        assert_eq!(
            config_redactor.redact("tiny 1234567 12345678 普通秘密值八个汉字"),
            "tiny 1234567 [REDACTED] [REDACTED]"
        );

        // 4. 16 KiB 高重复长凭据叠加短子串必须在线性时间内构造并完成最长匹配。
        let huge = "x".repeat(16_385);
        let medium = "x".repeat(128);
        let large_redactor = Redactor::new(
            [huge.as_str(), medium.as_str(), "xx"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::None,
        );
        assert_eq!(
            large_redactor.redact(&format!("head {huge} mid {medium} tail")),
            "head [REDACTED] mid [REDACTED] tail"
        );
    }

    #[test]
    fn shape_rules_redact_credentials_and_preserve_json_and_prose() {
        let redactor = Redactor::new(
            Vec::<&str>::new(),
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::Full,
        );

        let jwt =
            "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ1c2VyXzEyMyJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV";
        let tg_token = "123456789:AAH_abcdefghijklmnopqrstuvwxyz012345";
        for (input, expected) in [
            (
                "https://user:pass@example.test/v1",
                "https://[REDACTED]@example.test/v1",
            ),
            (
                "postgres://app:hunter2@db/mydb",
                "postgres://[REDACTED]@db/mydb",
            ),
            (
                "postgres://alice:p'assword@db.example/test",
                "postgres://[REDACTED]@db.example/test",
            ),
            ("bEaReR abc.DEF_123-+/=", "bEaReR [REDACTED]"),
            ("Invalid Bearer secret123.", "Invalid Bearer [REDACTED]"),
            (
                "Authorization: Bearer .secret123",
                "Authorization: Bearer [REDACTED]",
            ),
            ("Bearer .abc", "Bearer [REDACTED]"),
            (
                "Authorization: Token short",
                "Authorization: Token [REDACTED]",
            ),
            (
                "Proxy-Authorization: Basic dXNlcjpwYXNz",
                "Proxy-Authorization: Basic [REDACTED]",
            ),
            ("x-api-key: raw-secret-value", "x-api-key: [REDACTED]"),
            ("X-Api-Key: .secret123", "X-Api-Key: [REDACTED]"),
            ("X-Goog-Api-Key: AIzaShortVal", "X-Goog-Api-Key: [REDACTED]"),
            ("Basic dXNlcjpwYXNz", "Basic [REDACTED]"),
            ("Token .abc", "Token [REDACTED]"),
            ("Token ghp_abc123", "Token [REDACTED]"),
            ("Token abc-123", "Token [REDACTED]"),
            ("Token abcdefghijklmnop", "Token [REDACTED]"),
            (
                "https://example.test/?api_key=abc&x-api-key=def#fragment",
                "https://example.test/?api_key=[REDACTED]&x-api-key=[REDACTED]#fragment",
            ),
            (
                "https://example.test/?password=alpha;omega",
                "https://example.test/?password=[REDACTED]",
            ),
            (
                "https://example.test/?password=;hunter2",
                "https://example.test/?password=[REDACTED]",
            ),
            (
                "https://example.test/?password=alpha,omega",
                "https://example.test/?password=[REDACTED]",
            ),
            (
                "https://example.test/?password=alpha(omega)",
                "https://example.test/?password=[REDACTED]",
            ),
            (
                &format!("https://api.telegram.org/bot{tg_token}/getUpdates"),
                "https://api.telegram.org/bot[REDACTED]/getUpdates",
            ),
            (
                &format!("GET /file/bot{tg_token}/photos/file_0.jpg"),
                "GET /file/bot[REDACTED]/photos/file_0.jpg",
            ),
            (&format!("id_token={jwt}"), "id_token=[REDACTED]"),
            ("'sk-12345678901234567'", "'[REDACTED]'"),
            ("'a123456789012345678901234567890123456789'", "'[REDACTED]'"),
        ] {
            let once = redactor.redact(input);
            assert_eq!(once, expected, "input: {input}");
            assert_eq!(redactor.redact(&once), once, "二次脱敏必须保持幂等：{once}");
        }

        // 已知前缀全覆盖（总长 >= 20）。
        for prefix in [
            "sk-ant-",
            "sk-",
            "github_pat_",
            "ghp_",
            "gho_",
            "ghs_",
            "ghu_",
            "glpat-",
            "AIza",
            "AKIA",
            "ASIA",
            "xoxb-",
            "xoxa-",
            "xoxp-",
            "xoxr-",
            "xoxs-",
        ] {
            let key = format!("{prefix}{}", "A1".repeat(10));
            assert_eq!(
                redactor.redact(&format!("'{key}'")),
                "'[REDACTED]'",
                "{prefix}"
            );
        }

        // 查询参数全覆盖。
        for name in [
            "apiKey",
            "api-key",
            "ACCESS_TOKEN",
            "refresh-token",
            "token",
            "password",
            "passwd",
            "secret",
            "signature",
            "sig",
            "auth",
            "x_api_key",
        ] {
            assert_eq!(
                redactor.redact(&format!("?{name}=value&other=visible")),
                format!("?{name}=[REDACTED]&other=visible")
            );
        }

        // JSON 字符串中的 URL、端口+后续邮箱、含分号查询参数与 `\n` 转义后长串脱敏后仍保持合法 JSON。
        let json_body = r#"{"error":{"type":"invalid_request_error","message":"failed for https://example.com:443/v1?api_key=secret123;tail and contact=alice@example.com"}}"#;
        let redacted_json = redactor.redact(json_body);
        let parsed: serde_json::Value =
            serde_json::from_str(&redacted_json).expect("脱敏后 JSON 仍必须可解析");
        assert_eq!(
            parsed["error"]["message"],
            "failed for https://example.com:443/v1?api_key=[REDACTED] and contact=alice@example.com"
        );
        assert_eq!(redactor.redact(&redacted_json), redacted_json);

        let escaped_json = r#"{"error":{"code":"insufficient_quota","message":"trace:\nreq_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0"}}"#;
        let redacted_escaped = redactor.redact(escaped_json);
        let parsed_escaped: serde_json::Value =
            serde_json::from_str(&redacted_escaped).expect("保留 JSON 转义后仍必须可解析");
        assert_eq!(parsed_escaped["error"]["code"], "insufficient_quota");
        assert_eq!(parsed_escaped["error"]["message"], "trace:\n[REDACTED]");
        assert_eq!(redactor.redact(&redacted_escaped), redacted_escaped);

        // 局部已知值替换后再走形状规则应完整收敛，不留前缀/后缀。
        let partial_redactor = Redactor::new(
            ["secret-core"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::Full,
        );
        assert_eq!(
            partial_redactor
                .redact("https://u:secret-core@example.test/?api_key=pre-secret-core-post"),
            "https://[REDACTED]@example.test/?api_key=[REDACTED]"
        );
        assert_eq!(
            partial_redactor.redact("Bearer pre-secret-core-post"),
            "Bearer [REDACTED]"
        );
        assert_eq!(
            partial_redactor.redact("sk-pre-secret-core-post-1234567890"),
            "[REDACTED]"
        );
    }

    #[test]
    fn preserves_paths_ids_prose_and_explicit_only_request_ids() {
        let full = Redactor::new(
            ["", "tiny", "1234567"],
            KnownSecretPolicy::MinChars(8),
            ShapePolicy::Full,
        );
        for input in [
            "/home/user123/projects/configuration/really-long-directory-name/agent.toml",
            "0123456789abcdef0123456789abcdef01",
            "12345678-1234-4234-8234-123456789012",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "subscription_sharing_usage_limit_exceeded",
            "123456789012345678901234567890123456789012345",
            "a12345678901234567890123456789012345678",
            "sk-1234567890123456",
            "sonet",
            "tiny 1234567",
            "https://example.com:8443/v1,contact=alice@example.com",
            "ChatGPT token refresh failed: HTTP 500; request_id=refresh-request",
            "token refresh failed (invalid_grant); run lattice auth login chatgpt",
            "invalid token response",
            "invalid token expiry",
            "invalid token material or missing direct permission",
            "invalid access token in auth.json",
            "Token limit exceeded",
            "Token expired.",
            "Basic authentication required",
            "ChatGPT token refresh failed: HTTP 503; request_id=req_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0",
            "ChatGPT token refresh failed: HTTP 503; request_id=abc.123:req_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0",
            "HTTP 429 subscription_sharing_usage_limit_exceeded: limit; 请到 ChatGPT 设置查看用量 (request ID: req_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0)",
        ] {
            assert_eq!(full.redact(input), input, "不应误杀：{input}");
        }

        // 标签内的已知秘密仍先被替换，且同一合法 request_id 的剩余后缀不被第 7 条误杀。
        let partial_req_id = Redactor::new(
            ["frozen-secret"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::Full,
        );
        assert_eq!(
            partial_req_id.redact(
                "ChatGPT token refresh failed: HTTP 503; request_id=req-frozen-secret-01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0"
            ),
            "ChatGPT token refresh failed: HTTP 503; request_id=req-[REDACTED]-01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0"
        );

        // 超过 128 字符上限的伪造 request_id 不予豁免，避免恶意超长凭据借标签逃逸。
        let oversized_labeled = format!("err; request_id={}", "a1".repeat(65));
        assert_eq!(
            full.redact(&oversized_labeled),
            "err; request_id=[REDACTED]"
        );

        // 未带诊断标签的查询参数 `?request_id=<40+ 字符>` 仍应被不透明串规则遮蔽。
        assert_eq!(
            full.redact(
                "https://example.test/?request_id=req_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0"
            ),
            "https://example.test/?request_id=[REDACTED]"
        );

        // ExplicitOnly 保留长不透明 provider request_id，但仍脱敏已知凭据与显式前缀/JWT。
        let req_id_redactor = Redactor::new(
            ["frozen-secret"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::ExplicitOnly,
        );
        let long_req_id = "req_01J9X7K2M4N5P6Q7R8S9T0U1V2W3X4Y5Z6A7B8C9D0";
        assert_eq!(req_id_redactor.redact(long_req_id), long_req_id);
        assert_eq!(
            req_id_redactor.redact("req-frozen-secret-123"),
            "req-[REDACTED]-123"
        );
        assert_eq!(
            req_id_redactor.redact("sk-12345678901234567890"),
            "[REDACTED]"
        );
    }

    #[test]
    fn redacts_before_single_line_folding_and_character_truncation() {
        let redactor = Redactor::new(
            ["secret value", "boundary-secret-token"],
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::Full,
        );

        assert_eq!(
            redactor.redact_single_line("before\r\n\tBearer\nabc123\u{1b}\0  after"),
            "before Bearer [REDACTED] after"
        );
        assert_eq!(
            redactor.redact_single_line("prefix\nsecret value\nend"),
            "prefix [REDACTED] end"
        );

        // 秘密横跨 max_chars 截断边界时必须先替换再截断，绝不漏出前半截秘密。
        let cross_boundary = format!("{} boundary-secret-token tail", "界".repeat(20));
        let bounded = redactor.redact_diagnostic(&cross_boundary, 28);
        assert_eq!(bounded.chars().count(), 28);
        assert!(bounded.ends_with('…'));
        assert!(!bounded.contains("boundary"));
        assert!(bounded.contains("[REDA"));

        assert_eq!(truncate_chars("界界界", 0), "");
        assert_eq!(truncate_chars("界界界", 1), "…");
        assert_eq!(truncate_chars("界界界", 3), "界界界");
        assert_eq!(truncate_chars("界界界界", 3), "界界…");
        assert_eq!(
            bound_single_line("  第一行\r\n\t第二行\u{1b}  ", 20),
            "第一行 第二行"
        );
    }

    #[test]
    fn opaque_value_redaction_stays_linear_on_large_segmented_inputs() {
        let redactor = Redactor::new(
            Vec::<&str>::new(),
            KnownSecretPolicy::AnyNonEmpty,
            ShapePolicy::Full,
        );
        let segment = format!("{}.", "a1".repeat(20));
        let count = 512 * 1024 / segment.len();
        let input = segment.repeat(count);
        let expected = truncate_chars(&format!("{REDACTED}.").repeat(count), 1024);

        let started = std::time::Instant::now();
        let actual = redactor.redact_diagnostic(&input, 1024);
        let elapsed = started.elapsed();
        assert_eq!(actual, expected);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "512 KiB 分段长串脱敏必须保持线性时间，实测耗时：{elapsed:?}"
        );

        // 前置 `; request_id=` 拼接超长分段串时也必须线性完成且全部 40 字符段均被遮蔽。
        let labeled_input = format!("err; request_id={input}");
        let expected_labeled = truncate_chars(
            &format!("err; request_id={}", format!("{REDACTED}.").repeat(count)),
            1024,
        );
        let started_labeled = std::time::Instant::now();
        let actual_labeled = redactor.redact_diagnostic(&labeled_input, 1024);
        let elapsed_labeled = started_labeled.elapsed();
        assert_eq!(actual_labeled, expected_labeled);
        assert!(
            elapsed_labeled < std::time::Duration::from_millis(500),
            "带 `; request_id=` 前缀的 512 KiB 分段串必须线性完成，实测耗时：{elapsed_labeled:?}"
        );
    }
}
