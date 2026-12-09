// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 将 GFM AST 投影为自包含的白名单 HTML，并按纯文本字符数和块数切分。

use comrak::nodes::{ListType, Node, NodeValue, TableAlignment};
use comrak::{Arena, Options, parse_document};

/// 低于平台实测文本上限的保守预算，按纯文本 Unicode 字符计。
pub(crate) const MAX_RICH_MESSAGE_CHARS: usize = 30_000;
/// 低于平台实测块数上限的保守预算。
pub(crate) const MAX_RICH_MESSAGE_BLOCKS: usize = 400;
const MAX_CODE_LANGUAGE_BYTES: usize = 64;

/// 一段自包含闭合的富消息 HTML 及其纯文本回退。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RichChunk {
    pub(crate) html: String,
    pub(crate) plain: String,
    pub(crate) block_count: usize,
}

impl RichChunk {
    pub(crate) fn char_count(&self) -> usize {
        self.plain.chars().count()
    }

    fn append(&mut self, other: Self, separator: &str) {
        if other.html.is_empty() {
            return;
        }
        if !self.plain.is_empty() && !other.plain.is_empty() {
            self.plain.push_str(separator);
        }
        self.html.push_str(&other.html);
        self.plain.push_str(&other.plain);
        self.block_count += other.block_count;
    }

    fn wrap(mut self, opening: &str, closing: &str) -> Self {
        if !self.html.is_empty() {
            self.html = format!("{opening}{}{closing}", self.html);
            self.block_count += 1;
        }
        self
    }
}

fn markdown_options() -> Options<'static> {
    let mut options = Options::default();
    options.extension.table = true;
    options.extension.tasklist = true;
    options.extension.strikethrough = true;
    options.extension.cjk_friendly_emphasis = true;
    options
}

pub(crate) fn render_markdown_blocks(source: &str) -> Vec<RichChunk> {
    if source.trim().is_empty() {
        return Vec::new();
    }
    let arena = Arena::new();
    let root = parse_document(&arena, source, &markdown_options());
    let mut blocks = Vec::new();
    for node in root.children() {
        let chunk = render_block(node, 0);
        // 没有可见文字的块（如只含空白的代码块）不单独成片，免得纯文本降级时发出空消息。
        if chunk.plain.trim().is_empty() {
            continue;
        }
        if chunk.block_count > MAX_RICH_MESSAGE_BLOCKS
            || chunk.char_count() > MAX_RICH_MESSAGE_CHARS
        {
            blocks.extend(plain_paragraph_chunks(&chunk.plain));
        } else {
            blocks.push(chunk);
        }
    }
    if blocks.is_empty() {
        plain_paragraph_chunks(source)
    } else {
        blocks
    }
}

pub(crate) fn plain_paragraph_chunks(mut raw: &str) -> Vec<RichChunk> {
    let mut chunks = Vec::new();
    while !raw.is_empty() {
        let mut end = raw
            .char_indices()
            .nth(MAX_RICH_MESSAGE_CHARS)
            .map_or(raw.len(), |(i, _)| i);
        // 优先在窗口内最后一个换行处切开，但切出的前缀必须有可见文字。
        if end < raw.len()
            && let Some(newline) = raw[..end].rfind('\n')
            && !raw[..=newline].trim().is_empty()
        {
            end = newline + 1;
        }
        let piece = &raw[..end];
        if !piece.trim().is_empty() {
            let mut inline = Inline::default();
            inline.text(piece);
            chunks.push(inline.finish().wrap("<p>", "</p>"));
        }
        raw = &raw[end..];
    }
    chunks
}

pub(crate) fn pack_rich_chunks(blocks: Vec<RichChunk>) -> Vec<RichChunk> {
    let mut packed: Vec<RichChunk> = Vec::new();
    for chunk in blocks {
        if let Some(last) = packed.last_mut()
            && last.block_count + chunk.block_count <= MAX_RICH_MESSAGE_BLOCKS
            && last.char_count() + chunk.char_count() + 2 <= MAX_RICH_MESSAGE_CHARS
        {
            last.append(chunk, "\n\n");
        } else {
            packed.push(chunk);
        }
    }
    packed
}

pub(crate) fn select_rich_draft_tail(source: &str) -> Option<String> {
    let blocks = render_markdown_blocks(source);
    if blocks.is_empty() {
        return None;
    }
    let mut chars = 0;
    let mut count = 0;
    let mut start = blocks.len();
    for chunk in blocks.iter().rev() {
        let separator = usize::from(start < blocks.len()) * 2;
        if chars + chunk.char_count() + separator > MAX_RICH_MESSAGE_CHARS
            || count + chunk.block_count > MAX_RICH_MESSAGE_BLOCKS
        {
            break;
        }
        chars += chunk.char_count() + separator;
        count += chunk.block_count;
        start -= 1;
    }
    Some(
        blocks[start..]
            .iter()
            .map(|chunk| chunk.html.as_str())
            .collect(),
    )
}

fn escape_html_text(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_html_attr(raw: &str) -> String {
    escape_html_text(raw).replace('"', "&quot;")
}

fn sanitize_code_language(info: &str) -> Option<String> {
    let token = info
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()?;
    if token.is_empty()
        || token.len() > MAX_CODE_LANGUAGE_BYTES
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_+#.-".contains(&b))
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

struct Inline {
    chunk: RichChunk,
    at_line_start: bool,
    prev_space: bool,
}

impl Default for Inline {
    fn default() -> Self {
        Self {
            chunk: RichChunk::default(),
            at_line_start: true,
            prev_space: false,
        }
    }
}

impl Inline {
    fn text(&mut self, raw: &str) {
        self.chunk.plain.push_str(raw);
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    self.line_break();
                }
                '\n' => self.line_break(),
                '\t' => {
                    for _ in 0..4 {
                        self.space();
                    }
                }
                ' ' => self.space(),
                _ => {
                    match ch {
                        '&' => self.chunk.html.push_str("&amp;"),
                        '<' => self.chunk.html.push_str("&lt;"),
                        '>' => self.chunk.html.push_str("&gt;"),
                        _ => self.chunk.html.push(ch),
                    }
                    self.at_line_start = false;
                    self.prev_space = false;
                }
            }
        }
    }

    fn space(&mut self) {
        if self.at_line_start || self.prev_space {
            self.chunk.html.push_str("&nbsp;");
        } else {
            self.chunk.html.push(' ');
        }
        self.prev_space = true;
    }

    fn line_break(&mut self) {
        self.chunk.html.push_str("<br>");
        self.at_line_start = true;
        self.prev_space = false;
    }

    fn children<'a>(&mut self, node: Node<'a>, in_link: bool) {
        for child in node.children() {
            self.node(child, in_link);
        }
    }

    fn node<'a>(&mut self, node: Node<'a>, in_link: bool) {
        match &node.data().value {
            NodeValue::Text(text) => self.text(text),
            NodeValue::HtmlInline(text) => self.text(text),
            NodeValue::SoftBreak | NodeValue::LineBreak => self.text("\n"),
            NodeValue::Code(code) => {
                self.styled("<code>", "</code>", |inline| inline.text(&code.literal))
            }
            NodeValue::Strong(_) => {
                self.styled("<b>", "</b>", |inline| inline.children(node, in_link))
            }
            NodeValue::Emph(_) => {
                self.styled("<i>", "</i>", |inline| inline.children(node, in_link))
            }
            NodeValue::Strikethrough(_) => {
                self.styled("<s>", "</s>", |inline| inline.children(node, in_link))
            }
            NodeValue::Link(link) | NodeValue::Image(link) => {
                if !in_link && let Some(url) = sanitize_telegram_url(&link.url) {
                    self.styled(
                        &format!("<a href=\"{}\">", escape_html_attr(&url)),
                        "</a>",
                        |inline| inline.children(node, true),
                    );
                } else {
                    self.children(node, in_link);
                }
            }
            _ => self.children(node, in_link),
        }
    }

    fn styled(&mut self, opening: &str, closing: &str, render: impl FnOnce(&mut Self)) {
        let start = self.chunk.html.len();
        self.chunk.html.push_str(opening);
        render(self);
        if self.chunk.html.len() == start + opening.len() {
            self.chunk.html.truncate(start);
        } else {
            self.chunk.html.push_str(closing);
        }
    }

    fn finish(self) -> RichChunk {
        self.chunk
    }
}

fn render_inline<'a>(node: Node<'a>) -> RichChunk {
    let mut inline = Inline::default();
    inline.children(node, false);
    inline.finish()
}

fn render_children<'a>(node: Node<'a>, depth: usize) -> RichChunk {
    let mut result = RichChunk::default();
    for child in node.children() {
        result.append(render_block(child, depth), "\n\n");
    }
    result
}

fn render_block<'a>(node: Node<'a>, depth: usize) -> RichChunk {
    match &node.data().value {
        NodeValue::Paragraph => render_inline(node).wrap("<p>", "</p>"),
        NodeValue::Heading(heading) => {
            let level = heading.level.clamp(1, 6);
            render_inline(node).wrap(&format!("<h{level}>"), &format!("</h{level}>"))
        }
        NodeValue::List(list) => {
            let mut result = RichChunk::default();
            for (index, item) in node.children().enumerate() {
                let marker = match list.list_type {
                    ListType::Bullet => "• ".to_owned(),
                    ListType::Ordered => format!("{}. ", list.start + index),
                };
                result.append(render_item(item, list.tight, depth, &marker), "\n");
            }
            match list.list_type {
                ListType::Bullet => result.wrap("<ul>", "</ul>"),
                ListType::Ordered if list.start == 1 => result.wrap("<ol>", "</ol>"),
                ListType::Ordered => {
                    result.wrap(&format!("<ol start=\"{}\">", list.start), "</ol>")
                }
            }
        }
        NodeValue::BlockQuote => {
            let mut result = render_children(node, depth).wrap("<blockquote>", "</blockquote>");
            result.plain = result
                .plain
                .lines()
                .map(|line| format!("> {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            result
        }
        NodeValue::CodeBlock(code) => {
            let plain = code.literal.strip_suffix('\n').unwrap_or(&code.literal);
            if plain.trim().is_empty() {
                return RichChunk::default();
            }
            let class = if code.fenced {
                sanitize_code_language(&code.info)
            } else {
                None
            };
            let opening = class.map_or_else(
                || "<pre><code>".into(),
                |lang| format!("<pre><code class=\"language-{}\">", escape_html_attr(&lang)),
            );
            RichChunk {
                html: format!("{opening}{}</code></pre>", escape_html_text(plain)),
                plain: plain.into(),
                block_count: 1,
            }
        }
        NodeValue::ThematicBreak(_) => RichChunk {
            html: "<hr>".into(),
            plain: "———".into(),
            block_count: 1,
        },
        NodeValue::HtmlBlock(raw) => {
            // 块字面量自带结尾换行，它属于块边界，不是段内换行。
            let text = raw.literal.trim_end_matches(['\r', '\n']);
            if text.trim().is_empty() {
                return RichChunk::default();
            }
            let mut inline = Inline::default();
            inline.text(text);
            inline.finish().wrap("<p>", "</p>")
        }
        NodeValue::Table(table) => {
            let mut result = RichChunk::default();
            for row in node.children() {
                let header = matches!(row.data().value, NodeValue::TableRow(ref row) if row.header);
                let tag = if header { "th" } else { "td" };
                let mut cells = RichChunk::default();
                for (index, cell) in row.children().enumerate() {
                    let alignment = match table.alignments.get(index) {
                        Some(TableAlignment::Left) => " align=\"left\"",
                        Some(TableAlignment::Center) => " align=\"center\"",
                        Some(TableAlignment::Right) => " align=\"right\"",
                        _ => "",
                    };
                    let cell = render_inline(cell);
                    if index > 0 {
                        cells.plain.push_str(" | ");
                    }
                    cells.plain.push_str(&cell.plain);
                    cells
                        .html
                        .push_str(&format!("<{tag}{alignment}>{}</{tag}>", cell.html));
                }
                result.append(cells.wrap("<tr>", "</tr>"), "\n");
            }
            result.wrap("<table>", "</table>")
        }
        _ => render_children(node, depth),
    }
}

fn render_item<'a>(node: Node<'a>, tight: bool, depth: usize, marker: &str) -> RichChunk {
    let task = match &node.data().value {
        NodeValue::TaskItem(task) => Some(task.symbol.is_some()),
        _ => None,
    };
    let checkbox = match task {
        Some(true) => "<input type=\"checkbox\" checked>",
        Some(false) => "<input type=\"checkbox\">",
        None => "",
    };
    let mut result = RichChunk::default();
    let mut inline_count = 0;
    let mut has_blocks = false;
    for (index, child) in node.children().enumerate() {
        if matches!(child.data().value, NodeValue::Paragraph) {
            let mut paragraph = render_inline(child);
            if index == 0 && !checkbox.is_empty() {
                let gap = if paragraph.html.is_empty() { "" } else { " " };
                paragraph.html = format!("{checkbox}{gap}{}", paragraph.html);
            }
            if tight {
                // 紧凑列表项里的多个直属段落之间必有块级子元素，块标签自身已换行，不再补 `<br>`。
                if !paragraph.html.is_empty() {
                    inline_count += 1;
                }
                result.append(paragraph, "\n");
            } else {
                has_blocks |= !paragraph.html.is_empty();
                result.append(paragraph.wrap("<p>", "</p>"), "\n\n");
            }
        } else {
            let block = render_block(child, depth + 1);
            has_blocks |= !block.html.is_empty();
            result.append(block, "\n");
        }
    }
    if !checkbox.is_empty()
        && node
            .first_child()
            .is_none_or(|child| !matches!(child.data().value, NodeValue::Paragraph))
    {
        let gap = if result.html.is_empty() { "" } else { " " };
        result.html = format!("{checkbox}{gap}{}", result.html);
        inline_count += 1;
    }
    if has_blocks {
        result.block_count += inline_count;
    }
    let marker = match task {
        Some(true) => "☑ ",
        Some(false) => "☐ ",
        None => marker,
    };
    result.plain = format!("{}{marker}{}", "  ".repeat(depth), result.plain);
    // 空列表项仍有可见列表标记。
    result.html = format!("<li>{}</li>", result.html);
    result.block_count += 1;
    result
}
#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(source: &str) -> RichChunk {
        let mut chunks = pack_rich_chunks(render_markdown_blocks(source));
        assert_eq!(chunks.len(), 1, "夹具应得到一个富消息分片");
        chunks.remove(0)
    }

    #[test]
    fn maps_gfm_blocks_and_inline_styles() {
        let chunk = rendered(
            "# 标题\n\n**粗 `码`** *斜* ~~删~~\n\n3. 甲\n4. 乙\n\n> 引用\n>\n> > 嵌套\n\n---",
        );
        assert_eq!(
            chunk.html,
            "<h1>标题</h1><p><b>粗 <code>码</code></b> <i>斜</i> <s>删</s></p><ol start=\"3\"><li>甲</li><li>乙</li></ol><blockquote><p>引用</p><blockquote><p>嵌套</p></blockquote></blockquote><hr>"
        );
        assert_eq!(
            chunk.plain,
            "标题\n\n粗 码 斜 删\n\n3. 甲\n4. 乙\n\n> 引用\n> \n> > 嵌套\n\n———"
        );
        assert_eq!(chunk.block_count, 10);
    }

    #[test]
    fn cjk_friendly_emphasis_keeps_intraword_underscores() {
        assert_eq!(
            rendered(
                "这是**“重点”**内容，**结论。**后续说明，还有*（斜体）*与~~（删除）~~，但 foo_bar_baz 不应斜体。"
            )
            .html,
            "<p>这是<b>“重点”</b>内容，<b>结论。</b>后续说明，还有<i>（斜体）</i>与<s>（删除）</s>，但 foo_bar_baz 不应斜体。</p>"
        );
    }

    #[test]
    fn lists_count_containers_and_implicit_paragraphs() {
        let tight = rendered("- 父\n  - 子\n- [x] 已做\n- [ ] 待做");
        assert_eq!(
            tight.html,
            "<ul><li>父<ul><li>子</li></ul></li><li><input type=\"checkbox\" checked> 已做</li><li><input type=\"checkbox\"> 待做</li></ul>"
        );
        assert_eq!(tight.plain, "• 父\n  • 子\n☑ 已做\n☐ 待做");
        assert_eq!(tight.block_count, 7);
        let loose = rendered("- [x] 一\n\n  二\n\n- [ ] 三");
        assert_eq!(
            loose.html,
            "<ul><li><p><input type=\"checkbox\" checked> 一</p><p>二</p></li><li><p><input type=\"checkbox\"> 三</p></li></ul>"
        );
        assert_eq!(loose.block_count, 6);
        let mixed = rendered("- 前文\n  ```\n  code\n  ```\n  后文");
        assert_eq!(
            mixed.html,
            "<ul><li>前文<pre><code>code</code></pre>后文</li></ul>"
        );
        assert_eq!(mixed.block_count, 5, "两段直属文字各计一个隐含段落");
        let empty = rendered("- ");
        assert_eq!(empty.html, "<ul><li></li></ul>");
        assert_eq!(empty.block_count, 2);
        assert_eq!(
            rendered("- [ ] ").html,
            "<ul><li><input type=\"checkbox\"></li></ul>"
        );
        let nested_task = rendered("- [x]\n  - 子");
        assert_eq!(
            nested_task.html,
            "<ul><li><input type=\"checkbox\" checked> <ul><li>子</li></ul></li></ul>"
        );
        assert_eq!(
            nested_task.block_count, 5,
            "复选框与子列表并存时复选框计一个隐含段落"
        );
    }

    #[test]
    fn tables_preserve_alignment_and_inline_content() {
        let chunk = rendered(
            "| 左 | 中 | 右 |\n| :-- | :--: | --: |\n| `码` | [链](https://example.com/?a=1&b=2) | **粗** |",
        );
        assert_eq!(
            chunk.html,
            "<table><tr><th align=\"left\">左</th><th align=\"center\">中</th><th align=\"right\">右</th></tr><tr><td align=\"left\"><code>码</code></td><td align=\"center\"><a href=\"https://example.com/?a=1&amp;b=2\">链</a></td><td align=\"right\"><b>粗</b></td></tr></table>"
        );
        assert_eq!(chunk.plain, "左 | 中 | 右\n码 | 链 | 粗");
        assert_eq!(chunk.block_count, 3);
    }

    #[test]
    fn model_html_is_text_in_every_context() {
        let raw = "<tg-button>点击</tg-button> <tg-thinking>伪造</tg-thinking> <img src=\"x\"> <script>alert(1)</script> a & b < c > d";
        let escaped = "&lt;tg-button&gt;点击&lt;/tg-button&gt; &lt;tg-thinking&gt;伪造&lt;/tg-thinking&gt; &lt;img src=\"x\"&gt; &lt;script&gt;alert(1)&lt;/script&gt; a &amp; b &lt; c &gt; d";
        for source in [
            raw.to_owned(),
            format!("前 {raw}"),
            format!("[{raw}](https://example.com)"),
            format!("| 列 |\n| --- |\n| {raw} |"),
            format!("```\n{raw}\n```"),
        ] {
            let html = rendered(&source).html;
            assert!(html.contains(escaped), "模型文字应完整转义：{html}");
            for forbidden in ["<tg-", "<img", "<script"] {
                assert!(!html.contains(forbidden), "模型不得生成主动标签：{html}");
            }
        }
        assert_eq!(
            rendered("<script>alert(1)</script>\n").html,
            "<p>&lt;script&gt;alert(1)&lt;/script&gt;</p>"
        );
    }

    #[test]
    fn blocks_without_visible_text_are_skipped_and_blank_input_falls_back_to_source() {
        assert_eq!(rendered("```\n \n```\n\n正文").html, "<p>正文</p>");
        assert_eq!(
            rendered("```\n   \n```").html,
            "<p>```<br>&nbsp;&nbsp;&nbsp;<br>```</p>"
        );
        assert_eq!(rendered("| |\n| --- |").html, "<p>| |<br>| --- |</p>");
        assert!(render_markdown_blocks(" \n\t").is_empty());
    }

    #[test]
    fn plain_paragraphs_never_emit_blank_pieces() {
        let chunks = plain_paragraph_chunks(&format!("\n{}", "x".repeat(30_000)));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].char_count(), 30_000);
        assert_eq!(chunks[1].plain, "x");
        assert_eq!(
            plain_paragraph_chunks(&format!("{}\n   ", "x".repeat(30_000))).len(),
            1
        );
        assert!(plain_paragraph_chunks(" \n\t").is_empty());
    }

    #[test]
    fn safe_links_images_and_code_languages() {
        for (raw, expected) in [
            (
                "https://example.com/?a=1&b=2",
                "https://example.com/?a=1&amp;b=2",
            ),
            ("http://example.com", "http://example.com/"),
            ("mailto:a@example.com", "mailto:a@example.com"),
            ("tg://user?id=42", "tg://user?id=42"),
        ] {
            assert_eq!(
                rendered(&format!("[链]({raw})")).html,
                format!("<p><a href=\"{expected}\">链</a></p>")
            );
        }
        for raw in [
            "javascript:alert",
            "data:text/plain,x",
            "http://",
            "https://example.com/\u{0001}",
        ] {
            assert_eq!(sanitize_telegram_url(raw), None);
        }
        assert_eq!(
            rendered("![图片](https://example.com/x) ![拒绝](data:text/plain,x)").html,
            "<p><a href=\"https://example.com/x\">图片</a> 拒绝</p>"
        );
        assert_eq!(
            rendered("[![图](https://inner.test)](https://outer.test)").html,
            "<p><a href=\"https://outer.test/\">图</a></p>"
        );
        for (info, class) in [
            ("rust,no_run", Some("rust")),
            ("c++", Some("c++")),
            ("c#", Some("c#")),
            ("objective-c_2.0", Some("objective-c_2.0")),
            ("rust\" onclick=\"x", None),
            ("js<script>", None),
            ("中文", None),
        ] {
            let expected = match class {
                Some(lang) => format!("<pre><code class=\"language-{lang}\">x</code></pre>"),
                None => "<pre><code>x</code></pre>".into(),
            };
            assert_eq!(rendered(&format!("```{info}\nx\n```")).html, expected);
        }
        assert_eq!(sanitize_code_language(&"a".repeat(65)), None);
        assert_eq!(escape_html_attr("a\" & < >"), "a&quot; &amp; &lt; &gt;");
    }

    #[test]
    fn whitespace_and_breaks_preserve_visible_layout() {
        assert_eq!(rendered("甲\n乙  \n丙").html, "<p>甲<br>乙<br>丙</p>");
        assert_eq!(
            plain_paragraph_chunks("  首\r\n\t次  字")[0].html,
            "<p>&nbsp;&nbsp;首<br>&nbsp;&nbsp;&nbsp;&nbsp;次 &nbsp;字</p>"
        );
        assert_eq!(
            rendered("a **b**  c `d ` e").html,
            "<p>a <b>b</b> &nbsp;c <code>d </code>&nbsp;e</p>"
        );
        assert_eq!(
            rendered("```\n  a\n\n\tb  c\n```").html,
            "<pre><code>  a\n\n\tb  c</code></pre>"
        );
    }

    #[test]
    fn packs_at_character_and_block_boundaries_and_degrades_large_blocks() {
        let blocks = render_markdown_blocks(&"x\n\n".repeat(401));
        let packed = pack_rich_chunks(blocks);
        assert_eq!(packed.len(), 2);
        assert_eq!(packed[0].block_count, 400);
        assert_eq!(packed[1].html, "<p>x</p>");
        let packed = pack_rich_chunks(render_markdown_blocks(&format!(
            "{}\n\ny",
            "x".repeat(29997)
        )));
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].char_count(), 30000);
        let packed = pack_rich_chunks(render_markdown_blocks(&format!(
            "{}\n\ny",
            "x".repeat(29998)
        )));
        assert_eq!(packed.len(), 2);
        let chunks = render_markdown_blocks(&format!("```rust\n{}\n```", "x".repeat(30001)));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].html, format!("<p>{}</p>", "x".repeat(30000)));
        assert_eq!(chunks[1].html, "<p>x</p>");
        let huge_list = render_markdown_blocks(&"- x\n".repeat(400));
        assert_eq!(huge_list.len(), 1);
        assert!(huge_list[0].html.starts_with("<p>• x<br>• x"));
        assert_eq!(huge_list[0].block_count, 1);
        let nested = format!("{}{}", "- 父\n  - 子\n".repeat(99), "- 末\n".repeat(3));
        let at_limit = render_markdown_blocks(&nested);
        assert_eq!(at_limit[0].block_count, 400, "隐含段落也占用块预算");
        assert!(at_limit[0].html.starts_with("<ul>"));
        let over_limit = render_markdown_blocks(&format!("{nested}- 超限\n"));
        assert_eq!(over_limit[0].block_count, 1);
        assert!(
            over_limit[0]
                .html
                .starts_with("<p>• 父<br>&nbsp;&nbsp;• 子")
        );
        let lines = plain_paragraph_chunks(&format!("{}\n{}", "x".repeat(29990), "界".repeat(20)));
        assert_eq!(lines[0].char_count(), 29991);
        assert_eq!(lines[1].plain, "界".repeat(20));
    }

    #[test]
    fn streaming_fragments_are_closed_and_tail_uses_whole_blocks() {
        for (source, expected) in [
            ("**半截", "<p>**半截</p>"),
            (
                "```rust\nx",
                "<pre><code class=\"language-rust\">x</code></pre>",
            ),
            (
                "| 列 |\n| --- |\n| 半",
                "<table><tr><th>列</th></tr><tr><td>半</td></tr></table>",
            ),
            ("[]()", "<p>[]()</p>"),
            ("# ", "<p># </p>"),
        ] {
            assert_eq!(select_rich_draft_tail(source).as_deref(), Some(expected));
        }
        for source in ["", " \n\t"] {
            assert_eq!(select_rich_draft_tail(source), None);
        }
        let source = format!("{}\n\n末尾", "首".repeat(30000));
        assert_eq!(select_rich_draft_tail(&source), Some("<p>末尾</p>".into()));
        let source = format!("{}末尾", "x\n\n".repeat(400));
        let tail = select_rich_draft_tail(&source).unwrap();
        assert_eq!(tail, format!("{}<p>末尾</p>", "<p>x</p>".repeat(399)));
    }
}
