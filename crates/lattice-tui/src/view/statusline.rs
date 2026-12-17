// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;

pub(super) fn render(frame: &mut Frame, app: &App, browse: Option<&str>, area: Rect) {
    frame.render_widget(
        Paragraph::new(line(app, browse, usize::from(area.width))).style(status_surface_style()),
        area,
    );
}

/// 翻看提示与浏览时的操作提示合为一个字段。
fn browse_field(app: &App, below: usize, browse: Option<&str>) -> Option<String> {
    let scrolled = (!app.viewport.following() && below > 0).then(|| format!("↓ {below} 行"));
    match (scrolled, browse) {
        (Some(scrolled), Some(browse)) => Some(format!("{scrolled} · {browse}")),
        (scrolled, browse) => scrolled.or_else(|| browse.map(str::to_owned)),
    }
}

/// `browse` 是焦点在对话记录时光标处的操作提示，与翻看提示同占一个字段。
pub(super) fn line(app: &App, browse: Option<&str>, width: usize) -> Line<'static> {
    let dim = Style::default().fg(crate::theme::palette().status_fg);
    if width < 2 {
        return Line::from(Span::styled(" ".repeat(width), dim));
    }
    let below = app.viewport.hidden_below();
    let session = session_field(app.session_id);
    let head = app.current_head();
    let effort = head.effort.map(|effort| effort.to_string());
    let mut left = [
        Some(session.as_str()),
        (!head.agent.is_empty()).then_some(head.agent.as_str()),
        head.model.as_ref().map(|model| model.as_str()),
        head.provider.as_ref().map(|provider| provider.as_str()),
        effort.as_deref(),
    ];
    let mut right = [
        browse_field(app, below, browse),
        ctrl_c_visible(app).then(|| CTRL_C_HINT.into()),
        (app.drafts.is_editing() || (matches!(app.focus, Focus::Dock) && app.dock.shows_input()))
            .then(|| {
                if app.kitty_keyboard {
                    "Shift+Enter 换行"
                } else {
                    "Alt+Enter 换行"
                }
                .into()
            }),
        app.turn_usage.as_ref().and_then(format_turn),
        app.context_tokens.map(format_context),
        Some(activity_text(app)),
    ];
    let room = width.saturating_sub(2);
    // 先省略两个按键提示，再从最宽的字段开始省略；只剩一个字段时交给下方裁剪。
    for slot in [2, 1] {
        if fits(&left, &right, room) {
            break;
        }
        right[slot] = None;
    }
    while !fits(&left, &right, room) {
        let width_of = |slot: Slot| match slot {
            Slot::Left(index) => left[index].map(display_width),
            Slot::Right(index) => right[index].as_deref().map(display_width),
        };
        let present = TIE_ORDER
            .iter()
            .filter_map(|&slot| width_of(slot).map(|width| (slot, width)))
            .collect::<Vec<_>>();
        let widest = present.iter().map(|&(_, width)| width).max().unwrap_or(0);
        let Some(&(slot, _)) = present
            .iter()
            .find(|&&(_, width)| width == widest)
            .filter(|_| present.len() > 1)
        else {
            break;
        };
        match slot {
            Slot::Left(index) => left[index] = None,
            Slot::Right(index) => right[index] = None,
        }
    }
    let left = left.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let right_w = joined_width(right.iter().filter_map(|s| s.as_deref()));
    let gap = room.saturating_sub(display_width(&left) + right_w);
    let mut spans = vec![Span::styled(left, dim), Span::styled(" ".repeat(gap), dim)];
    let mut first = true;
    for (index, field) in right.into_iter().enumerate() {
        let Some(text) = field else {
            continue;
        };
        if !first {
            spans.push(Span::styled(" · ", dim));
        }
        first = false;
        if index == 5 {
            spans.push(Span::styled(text, activity_style(app.activity())));
        } else {
            spans.push(Span::styled(text, dim));
        }
    }
    let mut out = vec![Span::styled(" ", dim)];
    let mut remaining = room;
    for span in spans {
        let text = truncate_display(&span.content, remaining);
        remaining = remaining.saturating_sub(display_width(&text));
        let clipped = text.len() < span.content.len();
        out.push(Span::styled(text, span.style));
        if clipped {
            break;
        }
    }
    out.push(Span::styled(" ".repeat(remaining + 1), dim));
    Line::from(out)
}

#[derive(Clone, Copy)]
enum Slot {
    Left(usize),
    Right(usize),
}

/// 等宽字段的省略先后：上下文、本轮用量、档位、提供商、模型、session、agent、翻看提示、运行状态。
const TIE_ORDER: [Slot; 9] = [
    Slot::Right(4),
    Slot::Right(3),
    Slot::Left(4),
    Slot::Left(3),
    Slot::Left(2),
    Slot::Left(0),
    Slot::Left(1),
    Slot::Right(0),
    Slot::Right(5),
];

/// SessionId 只显示前 8 个字符，从启动起就显示。
fn session_field(id: lattice_local::SessionId) -> String {
    id.to_string().chars().take(8).collect()
}

fn fits(left: &[Option<&str>], right: &[Option<String>], room: usize) -> bool {
    let left_w = joined_width(left.iter().copied().flatten());
    let right_w = joined_width(right.iter().filter_map(|s| s.as_deref()));
    left_w + right_w + usize::from(left_w > 0 && right_w > 0) <= room
}

fn format_context(tokens: u64) -> String {
    format!("上下文 {}", format_tokens(tokens))
}

fn format_tokens(tokens: u64) -> String {
    if tokens < 1000 {
        tokens.to_string()
    } else {
        format!("{:.1}k", tokens as f64 / 1000.0)
    }
}

fn format_turn(usage: &lattice_local::UsageSummary) -> Option<String> {
    let mut parts = Vec::new();
    if usage.attempts > 0 {
        for (prefix, metric) in [("↑", &usage.input), ("↓", &usage.output)] {
            if !metric.overflowed
                && let Some(tokens) = metric.known
            {
                parts.push(format!("{prefix}{}", format_tokens(tokens)));
            }
        }
        if usage.input.complete
            && usage.cache_read.complete
            && let (Some(input), Some(cached)) = (usage.input.known, usage.cache_read.known)
            && input > 0
        {
            parts.push(format!(
                "缓存 {:.0}%",
                (cached as f64 / input as f64 * 100.0).round()
            ));
        }
    }
    let cost = &usage.cost;
    if !cost.overflowed {
        parts.push(match cost.known {
            Some(amount) => {
                let prefix = if amount.exact { "" } else { "≈" };
                if amount.usd > 0.0 && amount.usd < 0.01 {
                    format!("{prefix}<$0.01")
                } else {
                    format!("{prefix}${:.2}", amount.usd)
                }
            }
            None => "$?".into(),
        });
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_local::{CostEstimate, UsageCompleteness, UsageCompleteness::*};
    use serde_json::{Value, json};

    fn summary(
        attempts: impl IntoIterator<Item = (Value, UsageCompleteness, Option<(f64, bool)>)>,
    ) -> lattice_local::UsageSummary {
        lattice_local::UsageSummary::from_attempts(attempts.into_iter().map(
            |(usage, kind, cost)| {
                (
                    serde_json::from_value(usage).unwrap(),
                    kind,
                    cost.map(|(usd, exact)| CostEstimate { usd, exact }),
                )
            },
        ))
    }

    #[test]
    fn turn_fields_show_known_counts_with_independent_completeness() {
        let partial = summary([
            (
                json!({"input":1000,"output":100,"cache_read":200}),
                Complete,
                Some((0.024, true)),
            ),
            (json!({"output":20,"cache_read":0}), Partial, None),
        ]);
        assert_eq!(format_turn(&partial).as_deref(), Some("↑1.0k ↓120 ≈$0.02"));
        let missing_reasoning = summary([(
            json!({"input":12300,"output":1200,"cache_read":9840}),
            Complete,
            Some((0.04, true)),
        )]);
        assert_eq!(
            format_turn(&missing_reasoning).as_deref(),
            Some("↑12.3k ↓1.2k 缓存 80% $0.04")
        );
    }

    fn test_head(
        agent: &str,
        model: Option<&str>,
        provider: Option<&str>,
        effort: Option<lattice_local::Effort>,
    ) -> lattice_local::SessionHead {
        lattice_local::SessionHead {
            session_id: lattice_local::SessionId::parse("11111111111141118111111111111111")
                .unwrap(),
            position: lattice_local::NodeId(0),
            agent: agent.into(),
            model: model.map(|m| lattice_local::ModelId::parse(m).unwrap()),
            provider: provider.map(|p| lattice_local::ProviderId::parse(p).unwrap()),
            effort,
            node_names: vec![],
            settings_version: serde_json::from_value(json!("11".repeat(32))).unwrap(),
            turn_id: None,
            owner: false,
            diagnostic: None,
            path_replaced: false,
            has_older: None,
        }
    }

    #[test]
    fn effort_is_hidden_when_absent_and_omitted_before_equal_width_provider() {
        let mut app = super::super::tests::test_app();
        app.apply_view(lattice_local::LocalUpdate::Head(test_head(
            "a",
            Some("mmm"),
            Some("ppp"),
            Some(lattice_local::Effort::Low),
        )));
        assert!(line(&app, None, 200).to_string().contains("low"));
        let narrow = line(&app, None, 20).to_string();
        assert!(
            narrow.contains("ppp") && narrow.contains("mmm") && !narrow.contains("low"),
            "{narrow}"
        );
        app.apply_view(lattice_local::LocalUpdate::Head(test_head(
            "a",
            Some("mmm"),
            Some("ppp"),
            None,
        )));
        assert!(!line(&app, None, 200).to_string().contains("low"));
    }

    #[test]
    fn unreported_cache_read_hides_ratio_even_when_attempts_are_complete() {
        let usage = summary([
            (json!({"input":100,"cache_read":50}), Complete, None),
            (json!({"input":100}), Complete, None),
        ]);
        assert_eq!(usage.kind, Complete);
        assert_eq!(usage.cache_read.known, Some(50));
        assert!(usage.input.complete);
        assert!(!usage.cache_read.complete);
        assert_eq!(format_turn(&usage).as_deref(), Some("↑200 $?"));
    }

    #[test]
    fn unreported_cache_write_keeps_ratio_when_only_that_metric_is_partial() {
        let usage = summary([(json!({"input":100,"cache_read":50}), Partial, None)]);
        assert_eq!(usage.kind, Partial);
        assert_eq!(usage.cache_write.known, None);
        assert!(usage.input.complete);
        assert!(usage.cache_read.complete);
        assert!(!usage.cache_write.complete);
        assert_eq!(format_turn(&usage).as_deref(), Some("↑100 缓存 50% $?"));
    }

    #[test]
    fn empty_unknown_zero_and_cents_remain_distinct() {
        for (attempts, expected) in [
            (vec![], Some("$0.00")),
            (vec![(Value::Null, Partial, None)], Some("$?")),
            (
                vec![(
                    json!({"input":0,"output":0,"cache_read":0}),
                    Complete,
                    Some((0.0, true)),
                )],
                Some("↑0 ↓0 $0.00"),
            ),
            (
                vec![(json!({"cache_write":1}), Complete, Some((0.000001, true)))],
                Some("<$0.01"),
            ),
            (
                vec![(json!({"cache_write":1}), Complete, Some((0.000001, false)))],
                Some("≈<$0.01"),
            ),
            (
                vec![
                    (json!({"cache_write":0}), Complete, Some((0.0, true))),
                    (Value::Null, Partial, None),
                ],
                Some("≈$0.00"),
            ),
            (
                vec![
                    (json!({"cache_write":1}), Complete, Some((0.004, true))),
                    (json!({"cache_write":1}), Complete, Some((0.004, true))),
                ],
                Some("<$0.01"),
            ),
            (
                vec![
                    (json!({"cache_write":1}), Complete, Some((0.004, true))),
                    (json!({"cache_write":1}), Complete, Some((0.004, false))),
                ],
                Some("≈<$0.01"),
            ),
            (
                vec![
                    (json!({"cache_write":1}), Complete, Some((0.006, true))),
                    (json!({"cache_write":1}), Complete, Some((0.006, true))),
                ],
                Some("$0.01"),
            ),
            (
                vec![(json!({"cache_write":1}), Complete, Some((0.01, false)))],
                Some("≈$0.01"),
            ),
        ] {
            assert_eq!(
                format_turn(&summary(attempts.clone())).as_deref(),
                expected,
                "{attempts:?}"
            );
        }
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1000), "1.0k");
        assert_eq!(format_tokens(1250), "1.2k");
    }

    #[test]
    fn cache_ratio_uses_complete_weighted_counts_without_clamping() {
        for (attempts, kind, expected) in [
            (
                vec![
                    json!({"input":100,"cache_read":100}),
                    json!({"input":900,"cache_read":0}),
                ],
                Complete,
                "↑1.0k 缓存 10% $?",
            ),
            (
                vec![json!({"input":3,"cache_read":2})],
                Complete,
                "↑3 缓存 67% $?",
            ),
            (
                vec![json!({"input":8,"cache_read":1})],
                Complete,
                "↑8 缓存 13% $?",
            ),
            (
                vec![json!({"input":1,"cache_read":2})],
                Complete,
                "↑1 缓存 200% $?",
            ),
            (vec![json!({"input":0,"cache_read":1})], Complete, "↑0 $?"),
            (
                vec![json!({"input":10,"cache_read":0})],
                Partial,
                "↑10 缓存 0% $?",
            ),
            (vec![json!({"input":10})], Complete, "↑10 $?"),
            (vec![json!({"cache_read":0})], Complete, "$?"),
            (
                vec![json!({"input":10,"cache_read":0}), json!({"input":10})],
                Partial,
                "↑20 $?",
            ),
            (
                vec![json!({"input":10,"cache_read":0}), json!({"cache_read":0})],
                Partial,
                "↑10 $?",
            ),
        ] {
            assert_eq!(
                format_turn(&summary(
                    attempts.into_iter().map(|usage| (usage, kind, None))
                ))
                .unwrap_or_default(),
                expected
            );
        }
    }

    #[test]
    fn overflow_hides_the_affected_fields() {
        let overflow = summary([
            (
                json!({"input":u64::MAX,"output":1,"cache_read":1}),
                Complete,
                Some((f64::MAX, true)),
            ),
            (
                json!({"input":1,"output":1,"cache_read":1}),
                Complete,
                Some((f64::MAX, true)),
            ),
        ]);
        assert_eq!(format_turn(&overflow).as_deref(), Some("↓2"));
        let cache_overflow = summary([
            (
                json!({"input":1,"cache_read":u64::MAX}),
                Complete,
                Some((0.02, true)),
            ),
            (
                json!({"input":1,"cache_read":1}),
                Complete,
                Some((0.02, true)),
            ),
        ]);
        assert_eq!(format_turn(&cache_overflow).as_deref(), Some("↑2 $0.04"));
    }

    #[tokio::test(start_paused = true)]
    async fn narrow_statusline_omits_whole_usage_and_uses_display_width() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut app = super::super::tests::test_app();
            app.apply_view(lattice_local::LocalUpdate::Head(test_head(
                "agent",
                Some("m"),
                Some("p"),
                None,
            )));
            app.context_tokens = Some(1);
            app.turn_usage = Some(summary([(
                json!({"cache_write":1}),
                Partial,
                Some((123.45, false)),
            )]));
            let equal_width = line(&app, None, 50).to_string();
            assert!(equal_width.contains("≈$123.45"), "{equal_width}");
            assert!(!equal_width.contains("上下文"), "{equal_width}");

            app.apply_view(lattice_local::LocalUpdate::Head(test_head(
                "中文 agent",
                Some("模型很长很长很长 e\u{301}"),
                Some("provider"),
                None,
            )));
            app.context_tokens = Some(1);
            app.turn_usage = Some(summary([(
                json!({"input":12300,"output":1200,"cache_read":9840}),
                Complete,
                Some((0.04, true)),
            )]));
            app.phase = crate::app::TurnPhase::Cancelling;
            app.elapsed_secs = Some(12);
            let palette = crate::theme::palette();
            let cancelling = line(&app, None, 200);
            assert!(
                cancelling
                    .spans
                    .iter()
                    .any(|span| span.content == "取消中 12s"
                        && span.style.fg == Some(palette.status_cancel))
            );
            // 断连时只写“已离线”，替换运行状态，不计时。
            app.connected = false;
            app.last_ctrl_c = Some(tokio::time::Instant::now());
            let wide = line(&app, None, 200);
            assert!(wide.to_string().contains("再按 Ctrl+C 退出"));
            assert!(wide.to_string().contains("↑12.3k ↓1.2k 缓存 80% $0.04"));
            assert!(
                wide.spans.iter().any(
                    |span| span.content == "已离线" && span.style.fg == Some(palette.status_fg)
                )
            );
            assert!(!wide.to_string().contains("取消中"), "{wide}");
            let without_newline_hint = line(&app, None, 130).to_string();
            assert!(
                !without_newline_hint.contains("Alt+Enter 换行"),
                "{without_newline_hint}"
            );
            assert!(
                without_newline_hint.contains("再按 Ctrl+C 退出"),
                "{without_newline_hint}"
            );
            assert!(
                without_newline_hint.contains("↑12.3k ↓1.2k 缓存 80% $0.04"),
                "{without_newline_hint}"
            );
            let without_key_hints = line(&app, None, 110).to_string();
            assert!(
                !without_key_hints.contains("Alt+Enter 换行"),
                "{without_key_hints}"
            );
            assert!(
                !without_key_hints.contains("再按 Ctrl+C 退出"),
                "{without_key_hints}"
            );
            assert!(
                without_key_hints.contains("↑12.3k ↓1.2k 缓存 80% $0.04"),
                "{without_key_hints}"
            );
            let without_usage = line(&app, None, 100).to_string();
            for field in ["↑12.3k", "↓1.2k", "缓存", "$"] {
                assert!(!without_usage.contains(field), "{without_usage}");
            }
            for width in 0..=120 {
                let text = line(&app, None, width).to_string();
                assert_eq!(display_width(&text), width, "{width}: {text}");
                if text.contains("↑12.3k") {
                    assert!(text.contains("↓1.2k 缓存 80% $0.04"), "{text}");
                }
            }
            tokio::time::advance(CTRL_C_WINDOW).await;
            assert!(
                line(&app, None, 200)
                    .to_string()
                    .contains("再按 Ctrl+C 退出")
            );
            tokio::time::advance(std::time::Duration::from_millis(1)).await;
            let expired = line(&app, None, 200).to_string();
            assert!(!expired.contains("再按 Ctrl+C 退出"), "{expired}");
            assert!(expired.contains("Alt+Enter 换行"), "{expired}");
            assert!(expired.contains("↑12.3k ↓1.2k 缓存 80% $0.04"), "{expired}");
        })
        .await
        .expect("statusline 时间与裁剪测试超过总上限");
    }
}
