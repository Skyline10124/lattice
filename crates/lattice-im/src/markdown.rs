// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! GFM Markdown 到 Telegram `text + entities`（UTF-16 码元偏移）的确定性投影、
//! 4096 码元与 100 实体上限切分以及流式草稿截尾。

use std::cmp::Reverse;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthStr;

use crate::telegram::{TelegramEntityKind, TelegramMessageEntity};

/// Telegram 单条文本消息与草稿正文的最大 UTF-16 码元数（同时自动满足 `<= 4096` 个 Unicode 标量）。
pub(crate) const MAX_TELEGRAM_UTF16_UNITS: usize = 4096;

/// Telegram 单条消息允许携带的 `MessageEntity` 上限。
pub(crate) const MAX_TELEGRAM_ENTITIES_PER_MESSAGE: usize = 100;

const MAX_CODE_LANGUAGE_BYTES: usize = 64;

const MARKDOWN_OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_STRIKETHROUGH);

/// 渲染后的 Telegram 富文本消息（`entities` 偏移与长度以 `text` 的 UTF-16 码元计）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FormattedText {
    pub(crate) text: String,
    pub(crate) entities: Vec<TelegramMessageEntity>,
}

impl FormattedText {
    /// 构造不带任何实体的纯文本消息。
    pub(crate) fn plain(text: String) -> Self {
        Self {
            text,
            entities: Vec::new(),
        }
    }

    /// 返回正文的 UTF-16 码元长度。
    pub(crate) fn utf16_len(&self) -> usize {
        self.text.encode_utf16().count()
    }

    /// 在末尾追加一段不经 Markdown 解析的纯文本（例如系统尾注）。
    pub(crate) fn push_plain_str(&mut self, suffix: &str) {
        self.text.push_str(suffix);
    }
}

/// 将 GFM Markdown 渲染为符合 Telegram Bot API 嵌套与偏移规则的 [`FormattedText`]。
///
/// - 若输入为空，返回空 `FormattedText`；
/// - 若输入含非空白字符但经 Markdown 折叠后正文为空（如空链接 `[]()`），回退为原始纯文本，
///   避免生成空消息导致 `sendMessage` 失败。
pub(crate) fn render_markdown_to_telegram(source: &str) -> FormattedText {
    if source.is_empty() {
        return FormattedText::default();
    }

    let mut builder = MarkdownBuilder::default();
    for event in Parser::new_ext(source, MARKDOWN_OPTIONS) {
        builder.push_event(event);
    }
    let rendered = builder.finish();

    if rendered.text.trim().is_empty() && !source.trim().is_empty() {
        return FormattedText::plain(source.to_owned());
    }
    rendered
}

/// 将流式 Markdown 草稿渲染为 Telegram 富文本，并在超长时截取末尾 `<= 4096` UTF-16 码元。
///
/// 空输入直接返回空 `FormattedText`（用于初始空草稿与模型重试清空草稿）。
pub(crate) fn render_draft_to_telegram(markdown: &str) -> FormattedText {
    if markdown.is_empty() {
        return FormattedText::default();
    }
    let rendered = render_markdown_to_telegram(markdown);
    truncate_formatted_draft_tail(&rendered)
}

/// 截取富文本草稿的末尾 `<= 4096` UTF-16 码元（按 Unicode 标量边界截取，绝不切碎代理对或多字节字符），
/// 并将实体偏移重映射到截尾窗口，同时保证实体数不超过 100。
pub(crate) fn truncate_formatted_draft_tail(formatted: &FormattedText) -> FormattedText {
    let total_u16 = formatted.utf16_len();
    if total_u16 <= MAX_TELEGRAM_UTF16_UNITS
        && formatted.entities.len() <= MAX_TELEGRAM_ENTITIES_PER_MESSAGE
    {
        return formatted.clone();
    }

    let (byte_start, u16_start) = tail_window_start(&formatted.text, total_u16);
    slice_formatted(
        formatted,
        byte_start,
        formatted.text.len(),
        u16_start,
        total_u16,
    )
}

/// 将任意非空 [`FormattedText`] 切分为满足每段 `1..=4096` UTF-16 码元且 `entities.len() <= 100` 的有序消息序列
/// （拼接各分片的 `text` 精确还原原 `formatted.text`，跨分片实体自动拆分并维持严格嵌套）。
///
/// 切分优先级：段落边界（`\n\n`） -> 行边界（`\n`） -> UTF-16 码元 / 实体上限硬切。
pub(crate) fn split_formatted_chunks(formatted: &FormattedText) -> Vec<FormattedText> {
    if formatted.text.is_empty() {
        return Vec::new();
    }

    let text = formatted.text.as_str();
    let mut chunks = Vec::new();
    let mut byte_cursor = 0usize;
    let mut u16_cursor = 0usize;

    while byte_cursor < text.len() {
        let remaining = &text[byte_cursor..];
        let (mut window_rel_end, mut window_u16_len) =
            prefix_within_utf16_limit(remaining, MAX_TELEGRAM_UTF16_UNITS);
        let mut window_u16_end = u16_cursor + window_u16_len;

        // 若窗口内重叠实体超过 Telegram 100 实体上限，则将窗口收缩至第 101 个实体的起点之前。
        if let Some(cap_u16) =
            nth_overlapping_entity_start(&formatted.entities, u16_cursor, window_u16_end)
            && cap_u16 > u16_cursor
        {
            let (capped_rel_end, capped_u16_len) =
                prefix_within_utf16_limit(remaining, cap_u16 - u16_cursor);
            if capped_rel_end > 0 {
                window_rel_end = capped_rel_end;
                window_u16_len = capped_u16_len;
                window_u16_end = u16_cursor + window_u16_len;
            }
        }

        // 剩余内容整体落入单条上限：直接收尾。
        if byte_cursor + window_rel_end == text.len() {
            chunks.push(slice_formatted(
                formatted,
                byte_cursor,
                text.len(),
                u16_cursor,
                window_u16_end,
            ));
            break;
        }

        let window = &remaining[..window_rel_end];
        let split_rel = choose_split_offset(window);
        let split_u16 = window[..split_rel].encode_utf16().count();
        let next_byte = byte_cursor + split_rel;
        let next_u16 = u16_cursor + split_u16;

        chunks.push(slice_formatted(
            formatted,
            byte_cursor,
            next_byte,
            u16_cursor,
            next_u16,
        ));
        byte_cursor = next_byte;
        u16_cursor = next_u16;
    }

    chunks
}

fn choose_split_offset(window: &str) -> usize {
    if let Some(para_pos) = window.rfind("\n\n") {
        let split_at = para_pos + 2;
        if !window[..split_at].trim().is_empty() {
            return split_at;
        }
    }
    if let Some(line_pos) = window.rfind('\n') {
        let split_at = line_pos + 1;
        if !window[..split_at].trim().is_empty() {
            return split_at;
        }
    }
    window.len()
}

fn prefix_within_utf16_limit(text: &str, max_u16: usize) -> (usize, usize) {
    let mut u16_acc = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        let ch_u16 = ch.len_utf16();
        if u16_acc + ch_u16 > max_u16 {
            return (byte_idx, u16_acc);
        }
        u16_acc += ch_u16;
    }
    (text.len(), u16_acc)
}

fn tail_window_start(text: &str, total_u16: usize) -> (usize, usize) {
    if total_u16 <= MAX_TELEGRAM_UTF16_UNITS {
        return (0, 0);
    }
    let min_drop_u16 = total_u16 - MAX_TELEGRAM_UTF16_UNITS;
    let mut dropped_u16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if dropped_u16 >= min_drop_u16 {
            return (byte_idx, dropped_u16);
        }
        dropped_u16 += ch.len_utf16();
    }
    (text.len(), total_u16)
}

fn nth_overlapping_entity_start(
    entities: &[TelegramMessageEntity],
    range_start: usize,
    range_end: usize,
) -> Option<usize> {
    let mut count = 0usize;
    for entity in entities {
        let entity_end = entity.offset.saturating_add(entity.length);
        if entity_end <= range_start || entity.offset >= range_end {
            continue;
        }
        count += 1;
        if count > MAX_TELEGRAM_ENTITIES_PER_MESSAGE {
            return Some(entity.offset);
        }
    }
    None
}

fn slice_formatted(
    formatted: &FormattedText,
    byte_start: usize,
    byte_end: usize,
    u16_start: usize,
    u16_end: usize,
) -> FormattedText {
    let mut entities = Vec::new();
    for entity in &formatted.entities {
        let entity_end = entity.offset.saturating_add(entity.length);
        let clipped_start = entity.offset.max(u16_start);
        let clipped_end = entity_end.min(u16_end);
        if clipped_end > clipped_start {
            entities.push(TelegramMessageEntity {
                kind: entity.kind,
                offset: clipped_start - u16_start,
                length: clipped_end - clipped_start,
                url: entity.url.clone(),
                language: entity.language.clone(),
            });
        }
    }
    sort_entities_canonically(&mut entities);
    entities.truncate(MAX_TELEGRAM_ENTITIES_PER_MESSAGE);

    FormattedText {
        text: formatted.text[byte_start..byte_end].to_owned(),
        entities,
    }
}

fn entity_sort_rank(kind: TelegramEntityKind) -> u8 {
    match kind {
        TelegramEntityKind::Blockquote => 0,
        TelegramEntityKind::TextLink => 1,
        TelegramEntityKind::Bold => 2,
        TelegramEntityKind::Italic => 3,
        TelegramEntityKind::Strikethrough => 4,
        TelegramEntityKind::Code => 5,
        TelegramEntityKind::Pre => 6,
    }
}

fn sort_entities_canonically(entities: &mut [TelegramMessageEntity]) {
    entities.sort_by_key(|e| (e.offset, Reverse(e.length), entity_sort_rank(e.kind)));
}

fn sanitize_code_language(info: &str) -> Option<String> {
    let token = info
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()
        .unwrap_or("")
        .trim();
    if token.is_empty()
        || token.len() > MAX_CODE_LANGUAGE_BYTES
        || token.chars().any(|c| c.is_control() || !c.is_ascii())
    {
        return None;
    }
    Some(token.to_owned())
}

fn sanitize_telegram_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => {
            parsed.host()?;
            Some(parsed.into())
        }
        "mailto" | "tg" => Some(parsed.into()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PendingSep {
    #[default]
    None,
    Line,
    BlankLine,
}

#[derive(Clone, Debug)]
enum ActiveInlineKind {
    Bold,
    Italic,
    Strikethrough,
    TextLink { url: String },
}

impl ActiveInlineKind {
    fn same_style_family(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Bold, Self::Bold)
                | (Self::Italic, Self::Italic)
                | (Self::Strikethrough, Self::Strikethrough)
                | (Self::TextLink { .. }, Self::TextLink { .. })
        )
    }

    fn into_entity(self, offset: usize, length: usize) -> TelegramMessageEntity {
        match self {
            Self::Bold => TelegramMessageEntity {
                kind: TelegramEntityKind::Bold,
                offset,
                length,
                url: None,
                language: None,
            },
            Self::Italic => TelegramMessageEntity {
                kind: TelegramEntityKind::Italic,
                offset,
                length,
                url: None,
                language: None,
            },
            Self::Strikethrough => TelegramMessageEntity {
                kind: TelegramEntityKind::Strikethrough,
                offset,
                length,
                url: None,
                language: None,
            },
            Self::TextLink { url } => TelegramMessageEntity {
                kind: TelegramEntityKind::TextLink,
                offset,
                length,
                url: Some(url),
                language: None,
            },
        }
    }
}

struct ActiveInlineSpan {
    kind: ActiveInlineKind,
    start_utf16: usize,
}

#[derive(Clone, Copy)]
enum InlineTagMarker {
    Opened,
    Noop,
}

struct ListLevel {
    next_number: Option<u64>,
    had_item: bool,
}

struct ItemState {
    indent: String,
    pending_marker: Option<String>,
    has_block: bool,
}

struct CodeBlockBuffer {
    language: Option<String>,
    content: String,
}

#[derive(Default)]
struct TableCellBuilder {
    out: String,
    pending_space: bool,
}

impl TableCellBuilder {
    fn clear(&mut self) {
        self.out.clear();
        self.pending_space = false;
    }

    fn push_prose(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !self.out.is_empty() {
                    self.pending_space = true;
                }
            } else {
                if self.pending_space {
                    self.out.push(' ');
                    self.pending_space = false;
                }
                self.out.push(ch);
            }
        }
    }

    fn push_break(&mut self) {
        if !self.out.is_empty() {
            self.pending_space = true;
        }
    }

    fn push_code(&mut self, code: &str) {
        if code.is_empty() {
            return;
        }
        if self.pending_space {
            self.out.push(' ');
            self.pending_space = false;
        }
        for ch in code.chars() {
            match ch {
                '\r' | '\n' => self.out.push(' '),
                _ => self.out.push(ch),
            }
        }
    }

    fn finish(&mut self) -> String {
        self.pending_space = false;
        std::mem::take(&mut self.out)
    }
}

struct TableActiveLink {
    raw_url: String,
    safe_url: String,
    label_start_byte: usize,
}

struct TableBuffer {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_cell: TableCellBuilder,
    in_cell: bool,
    active_link: Option<TableActiveLink>,
    links: Vec<String>,
}

impl TableBuffer {
    fn intern_link(&mut self, safe_url: String) -> usize {
        if let Some(pos) = self.links.iter().position(|u| u == &safe_url) {
            pos + 1
        } else {
            self.links.push(safe_url);
            self.links.len()
        }
    }
}

#[derive(Default)]
struct MarkdownBuilder {
    text: String,
    utf16_len: usize,
    entities: Vec<TelegramMessageEntity>,
    pending_sep: PendingSep,
    blockquote_depth: usize,
    blockquote_start: Option<usize>,
    active_inlines: Vec<ActiveInlineSpan>,
    inline_markers: Vec<InlineTagMarker>,
    list_stack: Vec<ListLevel>,
    item_stack: Vec<ItemState>,
    code_block: Option<CodeBlockBuffer>,
    table: Option<TableBuffer>,
}

impl MarkdownBuilder {
    fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.text.push_str(s);
        self.utf16_len += s.encode_utf16().count();
    }

    fn push_char(&mut self, ch: char) {
        self.text.push(ch);
        self.utf16_len += ch.len_utf16();
    }

    fn flush_sep(&mut self) {
        if self.text.is_empty() {
            self.pending_sep = PendingSep::None;
            return;
        }
        match self.pending_sep {
            PendingSep::None => {}
            PendingSep::Line => {
                if !self.text.ends_with('\n') {
                    self.push_char('\n');
                }
            }
            PendingSep::BlankLine => {
                if !self.text.ends_with("\n\n") {
                    if self.text.ends_with('\n') {
                        self.push_char('\n');
                    } else {
                        self.push_str("\n\n");
                    }
                }
            }
        }
        self.pending_sep = PendingSep::None;
    }

    fn flush_item_prefix(&mut self) {
        if let Some(item) = self.item_stack.last_mut()
            && let Some(marker) = item.pending_marker.take()
        {
            let indent = item.indent.clone();
            self.push_str(&indent);
            self.push_str(&marker);
        }
    }

    fn prepare_inline_output(&mut self) {
        self.flush_sep();
        self.flush_item_prefix();
    }

    fn has_active_link(&self) -> bool {
        self.active_inlines
            .iter()
            .any(|span| matches!(span.kind, ActiveInlineKind::TextLink { .. }))
    }

    fn open_inline(&mut self, kind: ActiveInlineKind) {
        self.prepare_inline_output();
        if self
            .active_inlines
            .iter()
            .any(|span| span.kind.same_style_family(&kind))
        {
            self.inline_markers.push(InlineTagMarker::Noop);
            return;
        }
        self.active_inlines.push(ActiveInlineSpan {
            kind,
            start_utf16: self.utf16_len,
        });
        self.inline_markers.push(InlineTagMarker::Opened);
    }

    fn close_inline(&mut self) {
        let Some(marker) = self.inline_markers.pop() else {
            return;
        };
        if matches!(marker, InlineTagMarker::Noop) {
            return;
        }
        if let Some(span) = self.active_inlines.pop()
            && self.utf16_len > span.start_utf16
        {
            self.entities.push(
                span.kind
                    .into_entity(span.start_utf16, self.utf16_len - span.start_utf16),
            );
        }
    }

    fn emit_inline_code(&mut self, code: &str) {
        self.prepare_inline_output();
        if code.is_empty() {
            return;
        }
        // Telegram 禁止 `code` 与 `text_link`/`bold`/`italic`/`strikethrough` 重叠：
        // - 在链接内保留链接可点击性，代码按普通文字显示；
        // - 在粗体/斜体/删除线内将外层行内样式在代码前后拆分，保持双侧样式与等宽代码皆合法。
        if self.has_active_link() {
            self.push_str(code);
            return;
        }
        for span in &self.active_inlines {
            if self.utf16_len > span.start_utf16 {
                self.entities.push(
                    span.kind
                        .clone()
                        .into_entity(span.start_utf16, self.utf16_len - span.start_utf16),
                );
            }
        }
        let code_start = self.utf16_len;
        self.push_str(code);
        if self.utf16_len > code_start {
            self.entities.push(TelegramMessageEntity {
                kind: TelegramEntityKind::Code,
                offset: code_start,
                length: self.utf16_len - code_start,
                url: None,
                language: None,
            });
        }
        for span in &mut self.active_inlines {
            span.start_utf16 = self.utf16_len;
        }
    }

    fn push_event(&mut self, event: Event<'_>) {
        if let Some(ref mut cb) = self.code_block {
            match event {
                Event::Text(t) => cb.content.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let finished = self.code_block.take().expect("代码块缓冲应存在");
                    self.finish_code_block(finished);
                }
                _ => {}
            }
            return;
        }

        if let Some(ref mut table) = self.table {
            match event {
                Event::Start(Tag::TableHead | Tag::TableRow) => {
                    table.current_row.clear();
                }
                Event::Start(Tag::TableCell) => {
                    table.current_cell.clear();
                    table.active_link = None;
                    table.in_cell = true;
                }
                Event::End(TagEnd::TableCell) => {
                    if table.in_cell {
                        table.active_link = None;
                        let cell = table.current_cell.finish();
                        table.current_row.push(cell);
                        table.in_cell = false;
                    }
                }
                Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                    if !table.current_row.is_empty() {
                        let row = std::mem::take(&mut table.current_row);
                        table.rows.push(row);
                    }
                }
                Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                    if table.in_cell
                        && table.active_link.is_none()
                        && let Some(safe_url) = sanitize_telegram_url(&dest_url)
                    {
                        table.active_link = Some(TableActiveLink {
                            raw_url: dest_url.into_string(),
                            safe_url,
                            label_start_byte: table.current_cell.out.len(),
                        });
                    }
                }
                Event::End(TagEnd::Link | TagEnd::Image) => {
                    if table.in_cell
                        && let Some(link) = table.active_link.take()
                    {
                        let (label_empty, label_is_url) = {
                            let label = table.current_cell.out[link.label_start_byte..].trim();
                            let empty = label.is_empty();
                            let is_url = !empty
                                && (label == link.raw_url.trim()
                                    || label.trim_end_matches('/')
                                        == link.safe_url.trim_end_matches('/'));
                            (empty, is_url)
                        };
                        if !label_is_url {
                            let idx = table.intern_link(link.safe_url);
                            if label_empty {
                                table.current_cell.push_prose(&format!("[{idx}]"));
                            } else {
                                table.current_cell.push_prose(&format!(" [{idx}]"));
                            }
                        }
                    }
                }
                Event::Code(c) | Event::InlineMath(c) | Event::DisplayMath(c) => {
                    if table.in_cell {
                        table.current_cell.push_code(&c);
                    }
                }
                Event::Text(t) | Event::InlineHtml(t) | Event::Html(t) => {
                    if table.in_cell {
                        table.current_cell.push_prose(&t);
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if table.in_cell {
                        table.current_cell.push_break();
                    }
                }
                Event::End(TagEnd::Table) => {
                    let finished = self.table.take().expect("表格缓冲应存在");
                    self.finish_table(finished);
                }
                _ => {}
            }
            return;
        }

        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag_end) => self.end_tag(tag_end),
            Event::Text(t) => {
                self.prepare_inline_output();
                self.push_str(&t);
            }
            Event::Code(c) => self.emit_inline_code(&c),
            Event::SoftBreak | Event::HardBreak => {
                self.prepare_inline_output();
                self.push_char('\n');
            }
            Event::Rule => {
                self.start_block_inside_context();
                self.push_str("———");
                self.end_block_inside_context();
            }
            Event::TaskListMarker(checked) => {
                if let Some(item) = self.item_stack.last_mut() {
                    item.pending_marker = Some(if checked { "☑ " } else { "☐ " }.to_owned());
                }
                self.flush_sep();
                self.flush_item_prefix();
            }
            Event::Html(raw) => {
                let trimmed = raw.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    self.start_block_inside_context();
                    self.push_str(trimmed);
                    self.end_block_inside_context();
                }
            }
            Event::InlineHtml(raw) => {
                self.prepare_inline_output();
                self.push_str(&raw);
            }
            Event::FootnoteReference(label) => {
                self.prepare_inline_output();
                self.push_char('[');
                self.push_str(&label);
                self.push_char(']');
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                self.emit_inline_code(&math);
            }
        }
    }

    fn start_block_inside_context(&mut self) {
        if let Some(item) = self.item_stack.last() {
            if item.has_block {
                self.pending_sep = PendingSep::BlankLine;
            } else if item.pending_marker.is_none()
                && self.pending_sep == PendingSep::None
                && !self.text.ends_with('\n')
            {
                // 紧凑列表项已有行内文字后再出现代码块/引用/表格等块级元素时，用单换行分隔而不粘连。
                self.pending_sep = PendingSep::Line;
            }
            self.flush_sep();
            self.flush_item_prefix();
        } else {
            self.flush_sep();
        }
    }

    fn end_block_inside_context(&mut self) {
        if let Some(item) = self.item_stack.last_mut() {
            item.has_block = true;
            self.pending_sep = PendingSep::None;
        } else {
            self.pending_sep = PendingSep::BlankLine;
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.start_block_inside_context();
            }
            Tag::Heading { .. } => {
                self.start_block_inside_context();
                self.open_inline(ActiveInlineKind::Bold);
            }
            Tag::BlockQuote(_) => {
                if self.blockquote_depth == 0 {
                    self.start_block_inside_context();
                    self.blockquote_start = Some(self.utf16_len);
                } else if !self.text.is_empty() {
                    self.pending_sep = PendingSep::BlankLine;
                }
                self.blockquote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => sanitize_code_language(&info),
                    CodeBlockKind::Indented => None,
                };
                self.code_block = Some(CodeBlockBuffer {
                    language,
                    content: String::new(),
                });
            }
            Tag::List(first_number) => {
                if self.list_stack.is_empty() {
                    self.flush_sep();
                } else {
                    self.flush_item_prefix();
                    self.pending_sep = PendingSep::Line;
                }
                self.list_stack.push(ListLevel {
                    next_number: first_number,
                    had_item: false,
                });
            }
            Tag::Item => {
                let depth = self.list_stack.len();
                let (marker, need_newline) = match self.list_stack.last_mut() {
                    Some(level) => {
                        let had = level.had_item;
                        level.had_item = true;
                        let m = match &mut level.next_number {
                            Some(num) => {
                                let cur = *num;
                                *num = num.saturating_add(1);
                                format!("{cur}. ")
                            }
                            None => "• ".to_owned(),
                        };
                        (m, had)
                    }
                    None => ("• ".to_owned(), false),
                };
                if need_newline {
                    self.pending_sep = PendingSep::Line;
                }
                self.flush_sep();
                let indent = "  ".repeat(depth.saturating_sub(1));
                self.item_stack.push(ItemState {
                    indent,
                    pending_marker: Some(marker),
                    has_block: false,
                });
            }
            Tag::Strong => self.open_inline(ActiveInlineKind::Bold),
            Tag::Emphasis => self.open_inline(ActiveInlineKind::Italic),
            Tag::Strikethrough => self.open_inline(ActiveInlineKind::Strikethrough),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                if let Some(safe_url) = sanitize_telegram_url(&dest_url) {
                    self.open_inline(ActiveInlineKind::TextLink { url: safe_url });
                } else {
                    self.inline_markers.push(InlineTagMarker::Noop);
                }
            }
            Tag::Table(alignments) => {
                self.table = Some(TableBuffer {
                    alignments,
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    current_cell: TableCellBuilder::default(),
                    in_cell: false,
                    active_link: None,
                    links: Vec::new(),
                });
            }
            Tag::FootnoteDefinition(_)
            | Tag::MetadataBlock(_)
            | Tag::HtmlBlock
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell => {}
        }
    }

    fn end_tag(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Paragraph => {
                self.end_block_inside_context();
            }
            TagEnd::Heading(_) => {
                self.close_inline();
                self.end_block_inside_context();
            }
            TagEnd::BlockQuote(_) => {
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                if self.blockquote_depth == 0 {
                    if let Some(start) = self.blockquote_start.take()
                        && self.utf16_len > start
                    {
                        self.entities.push(TelegramMessageEntity {
                            kind: TelegramEntityKind::Blockquote,
                            offset: start,
                            length: self.utf16_len - start,
                            url: None,
                            language: None,
                        });
                    }
                    self.end_block_inside_context();
                }
            }
            TagEnd::Item => {
                self.item_stack.pop();
                self.pending_sep = PendingSep::Line;
            }
            TagEnd::List(_) => {
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.pending_sep = PendingSep::BlankLine;
                } else {
                    if let Some(parent_item) = self.item_stack.last_mut() {
                        parent_item.has_block = true;
                    }
                    self.pending_sep = PendingSep::Line;
                }
            }
            TagEnd::Strong
            | TagEnd::Emphasis
            | TagEnd::Strikethrough
            | TagEnd::Link
            | TagEnd::Image => {
                self.close_inline();
            }
            TagEnd::CodeBlock
            | TagEnd::Table
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::FootnoteDefinition
            | TagEnd::MetadataBlock(_)
            | TagEnd::HtmlBlock
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript => {}
        }
    }

    fn finish_code_block(&mut self, cb: CodeBlockBuffer) {
        let body = cb.content.strip_suffix('\n').unwrap_or(&cb.content);
        if body.is_empty() {
            return;
        }
        self.start_block_inside_context();
        let start = self.utf16_len;
        self.push_str(body);
        if self.utf16_len > start {
            self.entities.push(TelegramMessageEntity {
                kind: TelegramEntityKind::Pre,
                offset: start,
                length: self.utf16_len - start,
                url: None,
                language: cb.language,
            });
        }
        self.end_block_inside_context();
    }

    fn finish_table(&mut self, table: TableBuffer) {
        let rendered_table = format_table_as_pre(&table.rows, &table.alignments);
        if rendered_table.is_empty() {
            return;
        }
        self.start_block_inside_context();
        let start = self.utf16_len;
        self.push_str(&rendered_table);
        if self.utf16_len > start {
            self.entities.push(TelegramMessageEntity {
                kind: TelegramEntityKind::Pre,
                offset: start,
                length: self.utf16_len - start,
                url: None,
                language: None,
            });
        }
        for (idx, url) in table.links.into_iter().enumerate() {
            self.push_char('\n');
            self.push_str(&format!("[{}] ", idx + 1));
            let link_start = self.utf16_len;
            self.push_str(&url);
            if self.utf16_len > link_start {
                self.entities.push(TelegramMessageEntity {
                    kind: TelegramEntityKind::TextLink,
                    offset: link_start,
                    length: self.utf16_len - link_start,
                    url: Some(url),
                    language: None,
                });
            }
        }
        self.end_block_inside_context();
    }

    fn finish(mut self) -> FormattedText {
        // 兜底闭合任何未在异常流中弹出的行内/引用栈
        while !self.active_inlines.is_empty() {
            if let Some(span) = self.active_inlines.pop()
                && self.utf16_len > span.start_utf16
            {
                self.entities.push(
                    span.kind
                        .into_entity(span.start_utf16, self.utf16_len - span.start_utf16),
                );
            }
        }
        if let Some(start) = self.blockquote_start.take()
            && self.utf16_len > start
        {
            self.entities.push(TelegramMessageEntity {
                kind: TelegramEntityKind::Blockquote,
                offset: start,
                length: self.utf16_len - start,
                url: None,
                language: None,
            });
        }
        sort_entities_canonically(&mut self.entities);
        FormattedText {
            text: self.text,
            entities: self.entities,
        }
    }
}

fn format_table_as_pre(rows: &[Vec<String>], alignments: &[Alignment]) -> String {
    let col_count = rows
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(alignments.len());
    if col_count == 0 || rows.is_empty() {
        return String::new();
    }

    let mut widths = vec![3usize; col_count];
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(UnicodeWidthStr::width(cell.as_str()));
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    for (row_idx, row) in rows.iter().enumerate() {
        let mut line = String::new();
        for (col_idx, &width) in widths.iter().enumerate() {
            if col_idx > 0 {
                line.push_str(" | ");
            }
            let cell = row.get(col_idx).map(String::as_str).unwrap_or("");
            let align = alignments.get(col_idx).copied().unwrap_or(Alignment::None);
            let cell_w = UnicodeWidthStr::width(cell);
            let pad = width.saturating_sub(cell_w);
            let is_last_col = col_idx + 1 == widths.len();
            match align {
                Alignment::Right => {
                    for _ in 0..pad {
                        line.push(' ');
                    }
                    line.push_str(cell);
                }
                Alignment::Center => {
                    let left = pad / 2;
                    let right = pad - left;
                    for _ in 0..left {
                        line.push(' ');
                    }
                    line.push_str(cell);
                    if !is_last_col {
                        for _ in 0..right {
                            line.push(' ');
                        }
                    }
                }
                Alignment::Left | Alignment::None => {
                    line.push_str(cell);
                    if !is_last_col {
                        for _ in 0..pad {
                            line.push(' ');
                        }
                    }
                }
            }
        }
        lines.push(line);

        if row_idx == 0 {
            let sep = widths
                .iter()
                .map(|&w| "-".repeat(w))
                .collect::<Vec<_>>()
                .join("-|-");
            lines.push(sep);
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_utf16_slice(text: &str, offset: usize, length: usize) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16(&units[offset..offset + length]).expect("切片必须落在合法 UTF-16 边界")
    }

    fn assert_entities_valid(formatted: &FormattedText) {
        let total = formatted.utf16_len();
        assert!(
            formatted.entities.len() <= MAX_TELEGRAM_ENTITIES_PER_MESSAGE,
            "单条消息实体数超过 Telegram 上限: {}",
            formatted.entities.len()
        );
        for (i, a) in formatted.entities.iter().enumerate() {
            assert!(a.length > 0, "实体长度必须大于 0: {a:?}");
            assert!(
                a.offset + a.length <= total,
                "实体越界（total={total}）: {a:?}"
            );
            // 验证起止点均不切断 UTF-16 代理对
            let _ = extract_utf16_slice(&formatted.text, a.offset, a.length);

            for b in &formatted.entities[i + 1..] {
                let a_end = a.offset + a.length;
                let b_end = b.offset + b.length;
                let disjoint = a_end <= b.offset || b_end <= a.offset;
                let a_contains_b = a.offset <= b.offset && b_end <= a_end;
                let b_contains_a = b.offset <= a.offset && a_end <= b_end;
                assert!(
                    disjoint || a_contains_b || b_contains_a,
                    "实体不能部分交叉重叠: a={a:?}, b={b:?}"
                );
                if !disjoint {
                    assert!(
                        !matches!(
                            (a.kind, b.kind),
                            (TelegramEntityKind::Code | TelegramEntityKind::Pre, _)
                                | (_, TelegramEntityKind::Code | TelegramEntityKind::Pre)
                        ) || matches!(
                            (a.kind, b.kind),
                            (
                                TelegramEntityKind::Blockquote,
                                TelegramEntityKind::Code | TelegramEntityKind::Pre
                            ) | (
                                TelegramEntityKind::Code | TelegramEntityKind::Pre,
                                TelegramEntityKind::Blockquote
                            )
                        ),
                        "code/pre 不得与行内样式或链接重叠: a={a:?}, b={b:?}"
                    );
                    assert!(
                        !(a.kind == TelegramEntityKind::Blockquote
                            && b.kind == TelegramEntityKind::Blockquote),
                        "blockquote 不得嵌套 blockquote: a={a:?}, b={b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn renders_inline_styles_utf16_emoji_offsets_and_splits_code_out_of_bold() {
        let md = "你好 🎉 **加粗 `code` 续** *斜体* ~~删除~~ [链接](https://example.com/a?x=1) [危险](javascript:alert(1)) [`linkcode`](https://rust-lang.org)";
        let rendered = render_markdown_to_telegram(md);
        assert_entities_valid(&rendered);
        assert_eq!(
            rendered.text,
            "你好 🎉 加粗 code 续 斜体 删除 链接 危险 linkcode"
        );

        let by_slice: Vec<(TelegramEntityKind, String, Option<String>)> = rendered
            .entities
            .iter()
            .map(|e| {
                (
                    e.kind,
                    extract_utf16_slice(&rendered.text, e.offset, e.length),
                    e.url.clone(),
                )
            })
            .collect();
        assert_eq!(
            by_slice,
            vec![
                (TelegramEntityKind::Bold, "加粗 ".into(), None),
                (TelegramEntityKind::Code, "code".into(), None),
                (TelegramEntityKind::Bold, " 续".into(), None),
                (TelegramEntityKind::Italic, "斜体".into(), None),
                (TelegramEntityKind::Strikethrough, "删除".into(), None),
                (
                    TelegramEntityKind::TextLink,
                    "链接".into(),
                    Some("https://example.com/a?x=1".into())
                ),
                (
                    TelegramEntityKind::TextLink,
                    "linkcode".into(),
                    Some("https://rust-lang.org/".into())
                ),
            ]
        );
    }

    #[test]
    fn renders_headings_lists_tasks_quotes_code_blocks_tables_rules_and_raw_html() {
        let md = "\
# 标题 `fn`

- 普通项
  1. 子项一
  2. 子项二
- [ ] 待办
- [x] 已完成

> 外层引用
> > 内层嵌套引用
>
> 引用第二段

```rust,no_run
fn main() {
    println!(\"hi\");
}
```

| 名称 | 状态 |
| --- | ---: |
| IM 网关 | OK |

---

<div>原始 HTML</div>";

        let rendered = render_markdown_to_telegram(md);
        assert_entities_valid(&rendered);

        assert!(
            rendered
                .text
                .starts_with("标题 fn\n\n• 普通项\n  1. 子项一\n  2. 子项二\n☐ 待办\n☑ 已完成\n\n")
        );
        assert!(rendered.text.contains("———\n\n<div>原始 HTML</div>"));

        // 标题粗体与行内代码拆分且合法
        assert!(rendered.entities.iter().any(|e| {
            e.kind == TelegramEntityKind::Bold
                && extract_utf16_slice(&rendered.text, e.offset, e.length) == "标题 "
        }));
        assert!(rendered.entities.iter().any(|e| {
            e.kind == TelegramEntityKind::Code
                && extract_utf16_slice(&rendered.text, e.offset, e.length) == "fn"
        }));

        // 嵌套引用拍平为单层 blockquote
        let quotes: Vec<_> = rendered
            .entities
            .iter()
            .filter(|e| e.kind == TelegramEntityKind::Blockquote)
            .collect();
        assert_eq!(quotes.len(), 1);
        assert_eq!(
            extract_utf16_slice(&rendered.text, quotes[0].offset, quotes[0].length),
            "外层引用\n\n内层嵌套引用\n\n引用第二段"
        );

        // 代码块带清洗后的 language="rust"，表格渲染为对齐 pre 块
        let pres: Vec<_> = rendered
            .entities
            .iter()
            .filter(|e| e.kind == TelegramEntityKind::Pre)
            .collect();
        assert_eq!(pres.len(), 2);
        assert_eq!(pres[0].language.as_deref(), Some("rust"));
        assert_eq!(
            extract_utf16_slice(&rendered.text, pres[0].offset, pres[0].length),
            "fn main() {\n    println!(\"hi\");\n}"
        );
        assert_eq!(pres[1].language, None);
        let table_text = extract_utf16_slice(&rendered.text, pres[1].offset, pres[1].length);
        assert_eq!(table_text, "名称    | 状态\n--------|-----\nIM 网关 |   OK");
    }

    #[test]
    fn renders_partial_streaming_markdown_draft_and_truncates_tail_safely() {
        // 未闭合围栏代码块在流式草稿中自动闭合为合法 pre 实体
        let partial = "说明：\n\n```python\nprint(1)";
        let draft = render_draft_to_telegram(partial);
        assert_entities_valid(&draft);
        assert_eq!(draft.text, "说明：\n\nprint(1)");
        assert_eq!(draft.entities.len(), 1);
        assert_eq!(draft.entities[0].kind, TelegramEntityKind::Pre);
        assert_eq!(draft.entities[0].language.as_deref(), Some("python"));

        // 超长含 Emoji 代码块草稿截尾：保持 <= 4096 UTF-16 码元且不切碎代理对，实体重映射到截尾窗口
        let unit = "中🎉"; // 2 字符 = 3 UTF-16 码元
        let long_code = format!("```rust\n{}\n```", unit.repeat(2000)); // 6000 UTF-16 码元
        let truncated = render_draft_to_telegram(&long_code);
        assert_entities_valid(&truncated);
        assert!(truncated.utf16_len() <= MAX_TELEGRAM_UTF16_UNITS);
        assert!(truncated.utf16_len() >= MAX_TELEGRAM_UTF16_UNITS - 2);
        assert_eq!(truncated.entities.len(), 1);
        assert_eq!(truncated.entities[0].kind, TelegramEntityKind::Pre);
        assert_eq!(truncated.entities[0].offset, 0);
        assert_eq!(truncated.entities[0].length, truncated.utf16_len());
        assert_eq!(truncated.entities[0].language.as_deref(), Some("rust"));
    }

    #[test]
    fn splits_formatted_chunks_by_utf16_limit_and_100_entity_cap_preserving_text_and_entities() {
        // 1. 跨 4096 UTF-16 码元（含 Emoji）切分：每片 <= 4096 UTF-16 码元，拼接还原正文且 pre 实体自动拆分
        let long_code_body = format!("{}\n{}", "🎉".repeat(1500), "甲".repeat(2500)); // 3000 + 1 + 2500 = 5501 UTF-16
        let md = format!("```sh\n{long_code_body}\n```");
        let rendered = render_markdown_to_telegram(&md);
        let chunks = split_formatted_chunks(&rendered);
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks.iter().map(|c| c.text.as_str()).collect::<String>(),
            rendered.text
        );
        for chunk in &chunks {
            assert_entities_valid(chunk);
            assert!(chunk.utf16_len() <= MAX_TELEGRAM_UTF16_UNITS);
            assert_eq!(chunk.entities.len(), 1);
            assert_eq!(chunk.entities[0].kind, TelegramEntityKind::Pre);
            assert_eq!(chunk.entities[0].language.as_deref(), Some("sh"));
        }

        // 2. 短文本但含 135 个粗体实体：自动按 100 实体上限拆分为 2 片，零样式丢失
        let dense_md = (0..135)
            .map(|i| format!("**w{i}**"))
            .collect::<Vec<_>>()
            .join("\n");
        let dense = render_markdown_to_telegram(&dense_md);
        assert_eq!(dense.entities.len(), 135);
        let dense_chunks = split_formatted_chunks(&dense);
        assert_eq!(dense_chunks.len(), 2);
        assert_eq!(
            dense_chunks
                .iter()
                .map(|c| c.text.as_str())
                .collect::<String>(),
            dense.text
        );
        assert_eq!(dense_chunks[0].entities.len(), 100);
        assert_eq!(dense_chunks[1].entities.len(), 35);
        for chunk in &dense_chunks {
            assert_entities_valid(chunk);
        }
    }

    #[test]
    fn falls_back_to_raw_text_when_markdown_collapses_to_empty() {
        let rendered = render_markdown_to_telegram("[]()");
        assert_eq!(rendered.text, "[]()");
        assert!(rendered.entities.is_empty());
        assert_eq!(render_markdown_to_telegram(""), FormattedText::default());
        assert_eq!(render_draft_to_telegram(""), FormattedText::default());
    }

    #[test]
    fn preserves_inline_code_whitespace_and_links_inside_tables() {
        let md = "\
| 项 | 内容 |
| --- | --- |
| 命令 | 运行 `printf \"a  b\"`   与 `echo  ` |
| 重复空白 | `  a   b  `   `c  d` |
| 文档 | [Docs](https://example.com/documentation) |
| 复用与代码链接 | [Docs](https://example.com/documentation) 和 [`printf \"x  y\"`](https://example.com/printf) |
| 自显与非法链接 | [https://example.com/raw](https://example.com/raw) / [危险](javascript:alert(1)) / [](https://example.com/empty) |";

        let rendered = render_markdown_to_telegram(md);
        assert_entities_valid(&rendered);

        // 1. 代码片段内连续空格与尾随空格原样保留，普通文字多余空白仍折叠为单空格
        assert!(
            rendered.text.contains("运行 printf \"a  b\" 与 echo  \n"),
            "表格代码片段中的连续空格与尾随空格必须原样保留:\n{}",
            rendered.text
        );
        // CommonMark 规则对首尾各含空格的 `  a   b  ` 剥除一对边界空格得到 " a   b "，
        // 其内部 3 个空格、保留的首尾空格以及与 `c  d` 间折叠后的 1 个普通空格均应准确保留。
        assert!(
            rendered.text.contains("|  a   b  c  d\n"),
            "表格中相邻代码片段的内部空白必须保留:\n{}",
            rendered.text
        );

        // 2. 单元格内标注 [1]/[2]/[3]（重复 URL 复用同一编号，自显 URL 不重复编号，非法协议忽略）
        assert!(rendered.text.contains("Docs [1]"));
        assert!(rendered.text.contains("Docs [1] 和 printf \"x  y\" [2]"));
        assert!(
            rendered
                .text
                .contains("https://example.com/raw / 危险 / [3]")
        );

        // 3. 表格 pre 块下方输出去重后的引用行，并附带可点击 TextLink 实体（不与 pre 重叠）
        assert!(rendered.text.ends_with(
            "\n[1] https://example.com/documentation\n[2] https://example.com/printf\n[3] https://example.com/empty"
        ));
        let pres: Vec<_> = rendered
            .entities
            .iter()
            .filter(|e| e.kind == TelegramEntityKind::Pre)
            .collect();
        assert_eq!(pres.len(), 1);
        let links: Vec<(String, Option<String>)> = rendered
            .entities
            .iter()
            .filter(|e| e.kind == TelegramEntityKind::TextLink)
            .map(|e| {
                (
                    extract_utf16_slice(&rendered.text, e.offset, e.length),
                    e.url.clone(),
                )
            })
            .collect();
        assert_eq!(
            links,
            vec![
                (
                    "https://example.com/documentation".into(),
                    Some("https://example.com/documentation".into())
                ),
                (
                    "https://example.com/printf".into(),
                    Some("https://example.com/printf".into())
                ),
                (
                    "https://example.com/empty".into(),
                    Some("https://example.com/empty".into())
                ),
            ]
        );

        // 4. 引用块内的带链接表格仍满足 Telegram 嵌套合法性
        let quoted_table = "> | A |\n> | --- |\n> | [Docs](https://example.com/q) |";
        let quoted = render_markdown_to_telegram(quoted_table);
        assert_entities_valid(&quoted);
        assert!(
            quoted
                .entities
                .iter()
                .any(|e| e.kind == TelegramEntityKind::Blockquote)
        );
        assert!(
            quoted
                .entities
                .iter()
                .any(|e| e.kind == TelegramEntityKind::Pre)
        );
        assert!(quoted.entities.iter().any(|e| {
            e.kind == TelegramEntityKind::TextLink
                && e.url.as_deref() == Some("https://example.com/q")
        }));
    }
}
