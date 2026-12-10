// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Markdown is a presentation projection: neither parsed events nor layout enter Block storage.

use std::sync::LazyLock;

use comrak::nodes::{ListType, Node, NodeCodeBlock, NodeValue, Sourcepos};
use comrak::{Arena, Options, parse_document};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color as SyntaxColor, StyleModifier, Theme, ThemeItem, ThemeSettings};
use syntect::parsing::SyntaxSet;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::view::{Role, role_style};
use crate::wrapping::{expand_tabs_tracking, wrap};

fn markdown_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.table = true;
    options.extension.tasklist = true;
    options.extension.strikethrough = true;
    options.extension.autolink = true;
    options.extension.cjk_friendly_emphasis = true;
    options
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceElement {
    pub(crate) range: std::ops::Range<usize>,
    pub(crate) indent: usize,
}

/// 正文和源映射一起缓存；折行共享元素范围。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedLine {
    pub(crate) line: Line<'static>,
    pub(crate) element: Option<SourceElement>,
    pub(crate) ending_items: Vec<std::ops::Range<usize>>,
}

impl std::ops::Deref for RenderedLine {
    type Target = Line<'static>;
    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

impl std::fmt::Display for RenderedLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.line, f)
    }
}

fn mapped(
    lines: Vec<Line<'static>>,
    element: Option<SourceElement>,
) -> impl Iterator<Item = RenderedLine> {
    lines.into_iter().map(move |line| RenderedLine {
        line,
        element: element.clone(),
        ending_items: Vec::new(),
    })
}

fn source_element(source: &str, range: std::ops::Range<usize>) -> Option<SourceElement> {
    let text = source.get(range.clone())?;
    Some(SourceElement {
        range: range.start
            ..range
                .start
                .saturating_add(text.trim_end_matches(['\r', '\n']).len()),
        indent: 0,
    })
}

/// 正文只由原文与宽度决定；一次完整投影结束即回收不再使用的版本。
#[derive(Default)]
pub(crate) struct RenderCache {
    entries: std::collections::HashMap<u16, std::collections::HashMap<String, CachedBody>>,
}

struct CachedBody {
    lines: std::rc::Rc<Vec<RenderedLine>>,
    used: bool,
}

impl RenderCache {
    pub(crate) fn render(&mut self, source: &str, width: u16) -> std::rc::Rc<Vec<RenderedLine>> {
        let entries = self.entries.entry(width).or_default();
        if let Some(entry) = entries.get_mut(source) {
            entry.used = true;
            return entry.lines.clone();
        }
        let lines = std::rc::Rc::new(render(source, width));
        entries.insert(
            source.to_owned(),
            CachedBody {
                lines: lines.clone(),
                used: true,
            },
        );
        lines
    }

    pub(crate) fn finish_render(&mut self) {
        self.entries.retain(|_, entries| {
            entries.retain(|_, entry| std::mem::take(&mut entry.used));
            !entries.is_empty()
        });
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn cached_render_hits_and_reclaims_unused_widths_and_stream_versions() {
        let mut cache = RenderCache::default();
        let source = "# 标题\n\n```rust\nlet value = 42;\n```";
        let first = cache.render(source, 24);
        assert_eq!(*first, render(source, 24));
        assert!(
            Rc::ptr_eq(&first, &cache.render(source, 24)),
            "unchanged body must hit cache"
        );
        cache.finish_render();
        let old = Rc::downgrade(&first);
        drop(first);
        let narrow = cache.render(source, 12);
        let growing = cache.render(&format!("{source}\n追加"), 24);
        assert_eq!(*narrow, render(source, 12));
        assert_eq!(*growing, render(&format!("{source}\n追加"), 24));
        cache.finish_render();
        assert!(old.upgrade().is_none(), "unused width/source is reclaimed");
        assert!(Rc::ptr_eq(&narrow, &cache.render(source, 12)));
        cache.finish_render();
        let unused = Rc::downgrade(&growing);
        drop(growing);
        assert!(
            unused.upgrade().is_none(),
            "only the growing body was invalidated"
        );
        let remaining = Rc::downgrade(&narrow);
        drop(narrow);
        cache.finish_render();
        assert!(remaining.upgrade().is_none());
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[test]
    fn source_ranges_follow_wrapped_paragraphs_and_headings() {
        let source = "# 标题\n\nfirst **word**\nnext";
        let rendered = render(source, 8);
        let mapped: Vec<_> = rendered
            .iter()
            .map(|row| row.element.as_ref().map(|e| (e.range.clone(), e.indent)))
            .collect();
        assert_eq!(
            mapped,
            [
                Some((0..8, 0)),
                None,
                Some((10..29, 0)),
                Some((10..29, 0)),
                Some((10..29, 0))
            ]
        );
    }

    #[test]
    fn source_ranges_preserve_tabs_and_nested_list_quote_code_table_elements() {
        for (source, width, expected) in [
            (
                "- outer\n  - inner wide\n- last\n\n> quoted\n> words",
                12,
                vec![
                    Some(("- outer\n  - inner wide", 2)),
                    Some(("- inner wide", 4)),
                    Some(("- inner wide", 4)),
                    Some(("- last", 2)),
                    None,
                    Some(("quoted\n> words", 2)),
                    Some(("quoted\n> words", 2)),
                ],
            ),
            (
                "# 中\t题\n\n段\t落 宽\n\n> 👨‍👩‍👧‍👦\t尾",
                10,
                vec![
                    Some(("# 中\t题", 0)),
                    None,
                    Some(("段\t落 宽", 0)),
                    None,
                    Some(("👨‍👩‍👧‍👦\t尾", 2)),
                ],
            ),
            (
                "> ```\n> \t中 aa bb\n> \n> tail\n> ```",
                12,
                vec![
                    None,
                    Some(("\t中 aa bb", 6)),
                    Some(("\t中 aa bb", 6)),
                    Some(("", 4)),
                    Some(("tail", 4)),
                    None,
                ],
            ),
            (
                "| 中 | b |\n| -- | -- |\n| 宽字 | tail |",
                12,
                vec![
                    None,
                    Some(("| 中 | b |", 2)),
                    None,
                    Some(("| 宽字 | tail |", 2)),
                    Some(("| 宽字 | tail |", 2)),
                    None,
                ],
            ),
        ] {
            let rows = render(source, width);
            let actual: Vec<_> = rows
                .iter()
                .map(|r| {
                    r.element
                        .as_ref()
                        .map(|e| (source.get(e.range.clone()).unwrap(), e.indent))
                })
                .collect();
            assert_eq!(actual, expected, "{source}");
        }
    }
}

struct LineIndex {
    /// 每行在源串中的 `(起始字节, 不含行尾换行符的结束字节)`，按 0-based 行号索引。
    lines: Vec<(usize, usize)>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut lines = Vec::new();
        let mut ix = 0;
        while ix < bytes.len() {
            let start = ix;
            while ix < bytes.len() && bytes[ix] != b'\n' && bytes[ix] != b'\r' {
                ix += 1;
            }
            let content_end = ix;
            if ix < bytes.len() {
                if bytes[ix] == b'\r' {
                    ix += 1;
                    if ix < bytes.len() && bytes[ix] == b'\n' {
                        ix += 1;
                    }
                } else {
                    ix += 1;
                }
            }
            lines.push((start, content_end));
        }
        Self { lines }
    }

    fn line_bounds(&self, line_1based: usize) -> Option<(usize, usize)> {
        let idx = line_1based.checked_sub(1)?;
        self.lines.get(idx).copied()
    }

    fn range(&self, sp: Sourcepos) -> Option<std::ops::Range<usize>> {
        if sp.start.line == 0 || sp.end.line == 0 || sp.start.column == 0 {
            return None;
        }
        let (start_line_byte, start_line_end) = self.line_bounds(sp.start.line)?;
        let (end_line_byte, end_line_end) = self.line_bounds(sp.end.line)?;
        let start = start_line_byte
            .saturating_add(sp.start.column - 1)
            .min(start_line_end);
        let end = end_line_byte
            .saturating_add(sp.end.column)
            .min(end_line_end);
        (start <= end).then_some(start..end)
    }
}

pub(crate) fn render(source: &str, width: u16) -> Vec<RenderedLine> {
    // 解析前展开制表符，与 CommonMark 按源行行首计算制表位的规则一致。
    let mut tabs = Vec::new();
    let expanded = expand_tabs_tracking(source, |range, original| tabs.push((range, original)));
    let arena = Arena::new();
    let options = markdown_options();
    let root = parse_document(&arena, &expanded, &options);
    let line_index = LineIndex::new(&expanded);
    let mut lines = Renderer {
        source: &expanded,
        line_index: &line_index,
    }
    .blocks(root, usize::from(width), None, None);
    let original_offset = |offset: usize| {
        let preceding = tabs.partition_point(|(range, _)| range.start < offset);
        match preceding.checked_sub(1).and_then(|index| tabs.get(index)) {
            Some((range, original)) if offset < range.end => *original,
            Some((range, original)) => original
                .saturating_add(1)
                .saturating_add(offset.saturating_sub(range.end)),
            None => offset,
        }
    };
    for row in &mut lines {
        for range in &mut row.ending_items {
            *range = original_offset(range.start)..original_offset(range.end);
        }
        if let Some(element) = &mut row.element {
            element.range =
                original_offset(element.range.start)..original_offset(element.range.end);
            if source.get(element.range.clone()).is_none() {
                row.element = None;
            }
        }
    }
    lines
}

struct Renderer<'a> {
    source: &'a str,
    line_index: &'a LineIndex,
}

impl Renderer<'_> {
    fn node_range(&self, sp: Sourcepos) -> Option<std::ops::Range<usize>> {
        self.line_index.range(sp)
    }

    fn node_element(&self, sp: Sourcepos) -> Option<SourceElement> {
        let range = self.node_range(sp)?;
        source_element(self.source, range)
    }

    fn blocks<'a>(
        &self,
        container: Node<'a>,
        width: usize,
        tight_item: Option<SourceElement>,
        mut pending_checkbox: Option<bool>,
    ) -> Vec<RenderedLine> {
        let mut lines = Vec::new();
        let mut prev_was_tight_paragraph = false;

        for child in container.children() {
            let ast = child.data();
            match &ast.value {
                NodeValue::Paragraph => {
                    let is_tight = tight_item.is_some();
                    if !is_tight && !lines.is_empty() && !prev_was_tight_paragraph {
                        lines.extend(mapped(vec![Line::default()], None));
                    }
                    let mut spans = Vec::new();
                    if let Some(checked) = pending_checkbox.take() {
                        spans.push(Span::styled(
                            if checked { "☑ " } else { "☐ " },
                            role_style(Role::Assistant),
                        ));
                    }
                    spans.extend(self.inlines(child, role_style(Role::Assistant)));
                    let element = if is_tight {
                        tight_item.clone()
                    } else {
                        self.node_element(ast.sourcepos)
                    };
                    lines.extend(mapped(wrap(spans, width), element));
                    prev_was_tight_paragraph = is_tight;
                }
                NodeValue::Heading(_) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    let spans = self.inlines(
                        child,
                        role_style(Role::Assistant).add_modifier(Modifier::BOLD),
                    );
                    lines.extend(mapped(wrap(spans, width), self.node_element(ast.sourcepos)));
                }
                NodeValue::BlockQuote => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    let quoted = self.blocks(child, width.saturating_sub(2), None, None);
                    for mut line in quoted {
                        if let Some(element) = &mut line.element {
                            element.indent = element.indent.saturating_add(2);
                        }
                        for span in &mut line.line.spans {
                            span.style = span.style.patch(role_style(Role::DimMeta));
                        }
                        line.line
                            .spans
                            .insert(0, Span::styled("▎ ", role_style(Role::DimMeta)));
                        lines.push(line);
                    }
                }
                NodeValue::List(list) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    lines.extend(self.list(
                        child,
                        matches!(list.list_type, ListType::Ordered),
                        list.start,
                        list.tight,
                        width,
                    ));
                }
                NodeValue::CodeBlock(cb) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    let language = if cb.fenced {
                        cb.info.split_whitespace().next().unwrap_or("")
                    } else {
                        ""
                    };
                    let elements = self.code_block_line_elements(cb, ast.sourcepos);
                    lines.extend(code_block(
                        language,
                        &cb.literal,
                        width,
                        cb.closed,
                        elements,
                    ));
                }
                NodeValue::Table(_) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    lines.extend(self.table(child, width));
                }
                NodeValue::HtmlBlock(html) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    lines.extend(mapped(
                        wrap(
                            vec![Span::styled(
                                html.literal.trim_end_matches(['\r', '\n']).to_owned(),
                                role_style(Role::Assistant),
                            )],
                            width,
                        ),
                        None,
                    ));
                }
                NodeValue::ThematicBreak(_) => {
                    self.prepare_non_paragraph_block(
                        &mut lines,
                        &mut pending_checkbox,
                        &mut prev_was_tight_paragraph,
                        width,
                        &tight_item,
                    );
                    lines.extend(mapped(
                        vec![Line::from(Span::styled(
                            "─".repeat(width.min(8)),
                            role_style(Role::DimMeta),
                        ))],
                        None,
                    ));
                }
                _ => {}
            }
        }
        self.flush_pending_checkbox(&mut lines, &mut pending_checkbox, width, &tight_item);
        lines
    }

    fn prepare_non_paragraph_block(
        &self,
        lines: &mut Vec<RenderedLine>,
        pending_checkbox: &mut Option<bool>,
        prev_was_tight_paragraph: &mut bool,
        width: usize,
        tight_item: &Option<SourceElement>,
    ) {
        self.flush_pending_checkbox(lines, pending_checkbox, width, tight_item);
        if !lines.is_empty() && !*prev_was_tight_paragraph {
            lines.extend(mapped(vec![Line::default()], None));
        }
        *prev_was_tight_paragraph = false;
    }

    fn flush_pending_checkbox(
        &self,
        lines: &mut Vec<RenderedLine>,
        pending_checkbox: &mut Option<bool>,
        width: usize,
        tight_item: &Option<SourceElement>,
    ) {
        if let Some(checked) = pending_checkbox.take() {
            lines.extend(mapped(
                wrap(
                    vec![Span::styled(
                        if checked { "☑ " } else { "☐ " },
                        role_style(Role::Assistant),
                    )],
                    width,
                ),
                tight_item.clone(),
            ));
        }
    }

    fn code_block_line_elements(
        &self,
        cb: &NodeCodeBlock,
        sp: Sourcepos,
    ) -> Vec<Option<SourceElement>> {
        if sp.start.line == 0 {
            return Vec::new();
        }
        // 围栏代码块的正文从围栏行之后的第一行开始；缩进代码块从起始行本身开始。
        let body_start_line = if cb.fenced {
            sp.start.line.saturating_add(1)
        } else {
            sp.start.line
        };
        cb.literal
            .split_terminator('\n')
            .enumerate()
            .map(|(index, code_line)| {
                let (line_start, content_end) =
                    self.line_index.line_bounds(body_start_line + index)?;
                let line_slice = self.source.get(line_start..content_end)?;
                if line_slice.ends_with(code_line) {
                    let start = content_end - code_line.len();
                    source_element(self.source, start..content_end)
                } else {
                    None
                }
            })
            .collect()
    }

    fn inlines<'a>(&self, container: Node<'a>, style: Style) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for child in container.children() {
            spans.extend(self.inline_node(child, style));
        }
        spans
    }

    fn inline_node<'a>(&self, node: Node<'a>, style: Style) -> Vec<Span<'static>> {
        match &node.data().value {
            NodeValue::Text(text) => vec![Span::styled(text.to_string(), style)],
            NodeValue::HtmlInline(text) => vec![Span::styled(text.clone(), style)],
            NodeValue::Code(code) => vec![Span::styled(
                format!("`{}`", code.literal),
                Style {
                    fg: role_style(Role::Assistant).fg,
                    bg: None,
                    ..style
                },
            )],
            NodeValue::SoftBreak | NodeValue::LineBreak => vec![Span::raw("\n")],
            NodeValue::Emph(_) => self.inlines(node, style.add_modifier(Modifier::ITALIC)),
            NodeValue::Strong(_) => self.inlines(node, style.add_modifier(Modifier::BOLD)),
            NodeValue::Strikethrough(_) => {
                self.inlines(node, style.add_modifier(Modifier::CROSSED_OUT))
            }
            NodeValue::Link(link) | NodeValue::Image(link) => {
                let mut label = self.inlines(node, style);
                let label_text = plain(&label);
                let is_self_url = label_text == link.url
                    || (label_text.starts_with("www.")
                        && link.url.strip_prefix("http://") == Some(label_text.as_str()))
                    || link.url.strip_prefix("mailto:") == Some(label_text.as_str());
                if is_self_url {
                    for span in &mut label {
                        span.style = span.style.patch(role_style(Role::DimMeta));
                    }
                } else {
                    label.push(Span::styled(
                        format!(" ({})", link.url),
                        role_style(Role::DimMeta),
                    ));
                }
                label
            }
            _ => self.inlines(node, style),
        }
    }

    fn list<'a>(
        &self,
        list_node: Node<'a>,
        ordered: bool,
        start_number: usize,
        tight: bool,
        width: usize,
    ) -> Vec<RenderedLine> {
        let mut lines = Vec::new();
        let mut next_fallback_number = start_number;
        for child in list_node.children() {
            let ast = child.data();
            let task_checked = match &ast.value {
                NodeValue::Item(_) => None,
                NodeValue::TaskItem(task) => Some(task.symbol.is_some()),
                _ => continue,
            };
            let item_range = self.node_range(ast.sourcepos);
            let item_element = item_range
                .clone()
                .and_then(|range| source_element(self.source, range));
            // 列表元数据只记录起始序号；通过项的源码位置保留原文序号（含非连续编号）。
            let marker = if ordered {
                let number: String = item_range
                    .as_ref()
                    .and_then(|range| self.source.get(range.clone()))
                    .unwrap_or("")
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                let num = if number.is_empty() {
                    next_fallback_number.to_string()
                } else {
                    number
                };
                next_fallback_number = next_fallback_number.saturating_add(1);
                format!("{num}. ")
            } else {
                "• ".to_owned()
            };
            let indent = marker.width();
            let mut item = self.blocks(
                child,
                width.saturating_sub(indent),
                tight.then(|| item_element.clone()).flatten(),
                task_checked,
            );
            // 无序任务项用复选框替代项目符号（两者均占两列）；有序任务项保留序号。
            let marker = if task_checked.is_some() && !ordered {
                String::new()
            } else {
                marker
            };
            if item.is_empty() {
                item.extend(mapped(vec![Line::default()], None));
            }
            if let Some(last) = item.last_mut()
                && let Some(element) = item_element
            {
                last.ending_items.push(element.range);
            }
            for (index, mut line) in item.into_iter().enumerate() {
                if let Some(element) = &mut line.element {
                    element.indent = element.indent.saturating_add(indent);
                }
                line.line.spans.insert(
                    0,
                    Span::styled(
                        if index == 0 {
                            marker.clone()
                        } else {
                            " ".repeat(indent)
                        },
                        role_style(Role::Assistant),
                    ),
                );
                lines.push(line);
            }
        }
        lines
    }

    fn table<'a>(&self, table_node: Node<'a>, width: usize) -> Vec<RenderedLine> {
        let mut rows = Vec::new();
        let mut elements = Vec::new();
        for row_node in table_node.children() {
            let row_ast = row_node.data();
            if !matches!(row_ast.value, NodeValue::TableRow(_)) {
                continue;
            }
            elements.push(self.node_element(row_ast.sourcepos).map(|mut element| {
                element.indent = 2;
                element
            }));
            let mut row = Vec::new();
            for cell_node in row_node.children() {
                if !matches!(cell_node.data().value, NodeValue::TableCell) {
                    continue;
                }
                row.push(self.inlines(cell_node, role_style(Role::Assistant)));
            }
            rows.push(row);
        }
        table_lines(rows, width, elements)
    }
}

fn plain(spans: &[Span<'_>]) -> String {
    spans.iter().map(|span| span.content.as_ref()).collect()
}

// The transcript is redrawn every frame; only per-block parsing state is rebuilt.
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
// 高亮只给少数成分上色；未归类的代码用终端默认前景色。syntect 要求主题前景是具体颜色，
// 以 alpha 为 0 的取值标记“默认前景”，转换为终端颜色时换成 `Color::Reset`。
const DEFAULT_FOREGROUND: SyntaxColor = SyntaxColor {
    r: 0,
    g: 0,
    b: 0,
    a: 0,
};
static DARK_CODE_THEME: LazyLock<Theme> = LazyLock::new(|| code_theme(&crate::theme::DARK.code));
static LIGHT_CODE_THEME: LazyLock<Theme> = LazyLock::new(|| code_theme(&crate::theme::LIGHT.code));

fn current_code_theme() -> &'static Theme {
    match crate::theme::current() {
        crate::theme::Theme::Dark => &DARK_CODE_THEME,
        crate::theme::Theme::Light => &LIGHT_CODE_THEME,
    }
}

fn code_theme(colors: &crate::theme::CodeColors) -> Theme {
    Theme {
        settings: ThemeSettings {
            foreground: Some(DEFAULT_FOREGROUND),
            ..ThemeSettings::default()
        },
        scopes: [
            ("string, string punctuation, string constant", colors.string),
            (
                "constant.numeric, constant.language, support.constant",
                colors.constant,
            ),
            // TypeScript also uses entity.name for calls and unspecialized type references;
            // declarations have distinct suffixes (e.g. entity.name.type.alias.ts). Rust marks the
            // implemented type in `impl Item` as entity.name.impl, though it is a reference.
            (
                "entity.name - meta.function-call - entity.name.type.ts - entity.name.impl",
                colors.definition,
            ),
            (
                "comment, comment punctuation, comment constant",
                colors.comment,
            ),
            ("punctuation", colors.punctuation),
        ]
        .into_iter()
        .map(|(scope, [r, g, b])| ThemeItem {
            scope: scope.parse().expect("static code scope selector"),
            style: StyleModifier {
                foreground: Some(SyntaxColor { r, g, b, a: 255 }),
                ..StyleModifier::default()
            },
        })
        .collect(),
        ..Theme::default()
    }
}

fn code_block(
    language: &str,
    text: &str,
    width: usize,
    closed: bool,
    elements: Vec<Option<SourceElement>>,
) -> Vec<RenderedLine> {
    let dim = role_style(Role::DimMeta);
    let label = if language.is_empty() {
        "┌".to_owned()
    } else {
        format!("┌ {language}")
    };
    let mut title = String::new();
    let mut used = 0usize;
    for ch in label.chars() {
        let size = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used.saturating_add(size) > width {
            break;
        }
        title.push(ch);
        used = used.saturating_add(size);
    }
    let mut lines: Vec<_> = mapped(vec![Line::from(Span::styled(title, dim))], None).collect();
    let language = language.to_ascii_lowercase();
    let mut highlighter = if language.is_empty() || language == "diff" {
        None
    } else {
        SYNTAXES
            .find_syntax_by_token(&language)
            .map(|syntax| HighlightLines::new(syntax, current_code_theme()))
    };
    for (source_index, source) in text.split_terminator('\n').enumerate() {
        let indent = source
            .len()
            .saturating_sub(source.trim_start_matches(' ').len());
        let body = source.get(indent..).unwrap_or("");
        let element = elements
            .get(source_index)
            .cloned()
            .flatten()
            .map(|mut element| {
                element.indent = indent.saturating_add(2);
                element
            });
        let available = width.saturating_sub(2).saturating_sub(indent);
        let spans = if let Some(parser) = highlighter.as_mut() {
            match code_spans(parser, source, indent) {
                Ok(spans) => spans,
                Err(_) => {
                    // A failed parse may leave partial state. Keep the remaining text readable.
                    highlighter = None;
                    vec![Span::styled(body.to_owned(), role_style(Role::Assistant))]
                }
            }
        } else {
            plain_code_spans(&language, body, source)
        };
        for (index, mut line) in wrap(spans, available).into_iter().enumerate() {
            line.spans.insert(
                0,
                Span::styled(" ".repeat(indent), role_style(Role::Assistant)),
            );
            line.spans
                .insert(0, Span::styled(if index == 0 { "│ " } else { "┆ " }, dim));
            lines.push(RenderedLine {
                line,
                element: element.clone(),
                ending_items: Vec::new(),
            });
        }
    }
    if closed {
        lines.extend(mapped(
            vec![Line::from(Span::styled(
                if width > 0 { "└" } else { "" },
                dim,
            ))],
            None,
        ));
    }
    lines
}

fn code_spans(
    highlighter: &mut HighlightLines<'_>,
    source: &str,
    mut indent: usize,
) -> Result<Vec<Span<'static>>, syntect::Error> {
    // Parse the complete source line, including indentation and the required newline,
    // before stripping layout-only bytes. The caller reuses this state for the whole block.
    let source = format!("{source}\n");
    let ranges = highlighter.highlight_line(&source, &SYNTAXES)?;
    Ok(ranges
        .into_iter()
        .filter_map(|(style, text)| {
            let text = text.trim_end_matches('\n');
            let skip = indent.min(text.len());
            indent -= skip;
            let text = &text[skip..];
            let color = style.foreground;
            let fg = if color == DEFAULT_FOREGROUND {
                Color::Reset
            } else {
                Color::Rgb(color.r, color.g, color.b)
            };
            (!text.is_empty()).then(|| Span::styled(text.to_owned(), Style::default().fg(fg)))
        })
        .collect())
}

fn plain_code_spans(language: &str, text: &str, source: &str) -> Vec<Span<'static>> {
    let role = if language != "diff" {
        Role::Assistant
    } else if source.starts_with("---") || source.starts_with("+++") || source.starts_with("@@") {
        Role::DimMeta
    } else if source.starts_with('+') {
        Role::ToolOk
    } else if source.starts_with('-') {
        Role::ToolErr
    } else {
        Role::Assistant
    };
    vec![Span::styled(text.to_owned(), role_style(role))]
}

fn column_widths(natural: &[usize], width: usize) -> Vec<usize> {
    if natural.is_empty() {
        return Vec::new();
    }
    let natural: Vec<_> = natural.iter().map(|&value| value.max(2)).collect();
    let budget = width.saturating_sub(3 * natural.len() + 1);
    if natural.iter().sum::<usize>() <= budget {
        return natural;
    }
    if budget < 2 * natural.len() {
        return vec![2; natural.len()];
    }

    let average = budget / natural.len();
    let mut result = vec![0; natural.len()];
    let mut remaining = budget;
    let mut flexible = Vec::new();
    for (index, &value) in natural.iter().enumerate() {
        if value <= average {
            result[index] = value;
            remaining -= value;
        } else {
            flexible.push(index);
        }
    }
    // Enforce the lower bound before proportional allocation; never subtract a
    // rounded share from another column or let unsigned remaining width underflow.
    loop {
        let total: usize = flexible.iter().map(|&index| natural[index]).sum();
        let small: Vec<_> = flexible
            .iter()
            .copied()
            .filter(|&index| remaining * natural[index] < 2 * total)
            .collect();
        if small.is_empty() {
            break;
        }
        for index in small {
            result[index] = 2;
            remaining -= 2;
            flexible.retain(|&other| other != index);
        }
    }
    let total: usize = flexible.iter().map(|&index| natural[index]).sum();
    let mut remainders = Vec::new();
    for &index in &flexible {
        result[index] = remaining * natural[index] / total;
        remainders.push((index, remaining * natural[index] % total));
    }
    remainders.sort_by_key(|&(index, remainder)| (std::cmp::Reverse(remainder), index));
    let spare = budget - result.iter().sum::<usize>();
    for &(index, _) in remainders.iter().take(spare) {
        result[index] += 1;
    }
    result
}

fn table_lines(
    rows: Vec<Vec<Vec<Span<'static>>>>,
    width: usize,
    elements: Vec<Option<SourceElement>>,
) -> Vec<RenderedLine> {
    let columns = rows.first().map_or(0, Vec::len);
    let natural: Vec<_> = (0..columns)
        .map(|index| {
            rows.iter()
                .filter_map(|row| row.get(index))
                .map(|cell| {
                    plain(cell)
                        .split('\n')
                        .map(UnicodeWidthStr::width)
                        .max()
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0)
        })
        .collect();
    let widths = column_widths(&natural, width);
    let dim = role_style(Role::DimMeta);
    let border = |left: char, middle: char, right: char| {
        let mut border = String::from(left);
        for (index, &width) in widths.iter().enumerate() {
            border.push_str(&"─".repeat(width + 2));
            border.push(if index + 1 == columns { right } else { middle });
        }
        RenderedLine {
            line: Line::from(Span::styled(border, dim)),
            element: None,
            ending_items: Vec::new(),
        }
    };
    let mut lines = vec![border('┌', '┬', '┐')];
    for (index, row) in rows.into_iter().enumerate() {
        let cells: Vec<_> = row
            .into_iter()
            .zip(&widths)
            .map(|(cell, &width)| wrap(cell, width))
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for y in 0..height {
            let mut spans = vec![Span::styled("│", dim)];
            for (cell, &width) in cells.iter().zip(&widths) {
                spans.push(Span::raw(" "));
                let line = cell.get(y).cloned().unwrap_or_default();
                let padding = width.saturating_sub(line.width());
                spans.extend(line.spans);
                spans.push(Span::raw(" ".repeat(padding + 1)));
                spans.push(Span::styled("│", dim));
            }
            lines.push(RenderedLine {
                line: Line::from(spans),
                element: elements.get(index).cloned().flatten(),
                ending_items: Vec::new(),
            });
        }
        if index == 0 {
            lines.push(border('├', '┼', '┤'));
        }
    }
    lines.push(border('└', '┴', '┘'));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_code_tables_and_tiny_widths_are_safe() {
        let source = "> - ```rust\n>   \tindented code\n>   ```\n>\n> |a|b|\n> |-|-|\n> |中|word|";
        for width in 0..20 {
            let lines = render(source, width);
            assert!(!lines.is_empty());
            assert!(lines.iter().all(|line| line.to_string().starts_with("▎ ")));
        }
    }

    #[test]
    fn renders_cjk_friendly_emphasis_gfm_autolinks_task_lists_and_streaming_code_fences() {
        let cjk = render(
            "这是**“重点”**内容，**结论。**后续与*（斜体）*、~~（删除）~~，以及 foo_bar_baz",
            80,
        );
        assert_eq!(cjk.len(), 1);
        assert_eq!(
            cjk[0].to_string(),
            "这是“重点”内容，结论。后续与（斜体）、（删除），以及 foo_bar_baz"
        );
        let styled: Vec<(&str, Modifier)> = cjk[0]
            .spans
            .iter()
            .filter(|s| !s.style.add_modifier.is_empty())
            .map(|s| (s.content.as_ref(), s.style.add_modifier))
            .collect();
        assert_eq!(
            styled,
            vec![
                ("“重点”", Modifier::BOLD),
                ("结论。", Modifier::BOLD),
                ("（斜体）", Modifier::ITALIC),
                ("（删除）", Modifier::CROSSED_OUT),
            ]
        );

        // 扩展自动链接：裸 URL、www. 与邮箱只显示一次并着色为 DimMeta；显式链接保留 (URL)
        let links = render(
            "见 https://example.com/a. 以及 www.example.com/b 和 dev@example.com 与 [文档](https://example.com/doc)",
            120,
        );
        assert_eq!(
            links[0].to_string(),
            "见 https://example.com/a. 以及 www.example.com/b 和 dev@example.com 与 文档 (https://example.com/doc)"
        );
        for token in [
            "https://example.com/a",
            "www.example.com/b",
            "dev@example.com",
        ] {
            assert!(
                links[0]
                    .spans
                    .iter()
                    .any(|s| s.content == token && s.style == role_style(Role::DimMeta)),
                "自动链接 {token} 应使用 DimMeta 样式：{:?}",
                links[0].spans
            );
        }

        // 任务列表与非连续有序列表：无序任务项用复选框替代项目符号，有序任务项保留原序号
        let list = render("- [ ] 待办\n- [x] 完成\n\n5. [x] 第五项", 40);
        let list_text: Vec<String> = list.iter().map(ToString::to_string).collect();
        assert_eq!(list_text, vec!["☐ 待办", "☑ 完成", "", "5. ☑ 第五项"]);

        // 流式未闭合代码块不画底角线 └，闭合后补上
        let open_code: Vec<String> = render("```rust\nlet x = 1;", 40)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(open_code, vec!["┌ rust", "│ let x = 1;"]);
        let closed_code: Vec<String> = render("```rust\nlet x = 1;\n```", 40)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(closed_code, vec!["┌ rust", "│ let x = 1;", "└"]);
    }
}
