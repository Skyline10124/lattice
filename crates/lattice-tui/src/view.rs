// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{Activity, App, Block, Status, ToolState};
use crate::input::{CTRL_C_WINDOW, InputBuffer};
use crate::wrapping;
use lattice_local::{NoticeLevel, PublicTurnOutcome};

pub(crate) mod browse;
pub(crate) use browse::Focus;
mod comments;
pub(crate) use comments::CommentNavigation;
mod dock;
mod statusline;
pub(crate) use dock::{Dock, DockIntent, DockState, ModelQuery, Panel, PanelChoice};

#[cfg(test)]
pub(crate) fn statusline_text(app: &App, width: usize) -> String {
    statusline::line(app, None, width).to_string()
}

const CTRL_C_HINT: &str = "再按 Ctrl+C 退出";

pub(crate) struct Viewport {
    /// First visible transcript row.
    scroll: usize,
    /// While true, `scroll` is pinned to the bottom on every content change.
    follow: bool,
    /// 最近一次已知的对话记录行数与视口高度；statusline 据此算下方行数，
    /// 不再为一个提示重渲染整段对话记录。
    rows: usize,
    height: usize,
}

impl Viewport {
    pub(crate) fn new() -> Self {
        Self {
            scroll: 0,
            follow: true,
            rows: 0,
            height: 0,
        }
    }

    /// Content changed to `content_rows`; viewport height is `height`.
    pub(crate) fn on_content_changed(&mut self, content_rows: usize, height: usize) {
        if (self.rows, self.height) == (content_rows, height) {
            return;
        }
        let shrank = content_rows < self.rows || height != self.height;
        (self.rows, self.height) = (content_rows, height);
        let max = content_rows.saturating_sub(height);
        if self.follow {
            self.scroll = max;
        } else if shrank {
            self.scroll = self.scroll.min(max);
        }
    }

    /// 浏览时 Dock 占位/释放不等于用户滚动：视图不动，允许底部暂留空行。
    pub(crate) fn on_dock_changed(&mut self, content_rows: usize, height: usize) {
        (self.rows, self.height) = (content_rows, height);
    }

    pub(crate) fn page_up(&mut self, height: usize) {
        self.height = height;
        self.follow = false;
        self.scroll = self.scroll.saturating_sub(height.saturating_sub(1));
    }

    #[rustfmt::skip]
    pub(crate) fn page_down(&mut self, content_rows: usize, height: usize) {
        (self.rows, self.height) = (content_rows, height);
        if self.follow { return; }
        let max = content_rows.saturating_sub(height);
        self.scroll = self.scroll.saturating_add(height.saturating_sub(1)).min(max);
        if self.scroll >= max { self.follow = true; }
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_bottom(&mut self, content_rows: usize, height: usize) {
        (self.rows, self.height) = (content_rows, height);
        self.follow = true;
        self.scroll = content_rows.saturating_sub(height);
    }

    pub(crate) fn scroll(&self) -> usize {
        self.scroll
    }

    pub(crate) fn following(&self) -> bool {
        self.follow
    }

    /// 视图下方尚未显示的对话记录行数。
    pub(crate) fn hidden_below(&self) -> usize {
        self.rows
            .saturating_sub(self.scroll.saturating_add(self.height))
    }
}

/// 合同中的六种界面前景角色；语法高亮另有配色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    User,
    Assistant,
    ToolOk,
    ToolErr,
    Warn,
    DimMeta,
}

/// 前景角色按启动时选定的配色取值；正文（Assistant）用终端默认前景色。
fn role_color(role: Role) -> Color {
    let palette = crate::theme::palette();
    match role {
        Role::User => palette.user,
        Role::Assistant => Color::Reset,
        Role::ToolOk => palette.tool_ok,
        Role::ToolErr => palette.tool_err,
        Role::Warn => palette.warn,
        Role::DimMeta => palette.dim,
    }
}

pub(crate) fn role_style(role: Role) -> Style {
    Style::default().fg(role_color(role))
}

/// statusline 底色上的文字；运行状态另按 `activity_style` 着色。
fn status_surface_style() -> Style {
    let palette = crate::theme::palette();
    Style::default().fg(palette.status_fg).bg(palette.status_bg)
}

/// Status symbols.
#[rustfmt::skip]
pub(crate) fn symbol(state: SymbolKind) -> &'static str {
    match state {
        SymbolKind::Running => "·",
        SymbolKind::Ok => "✓",
        SymbolKind::Failed | SymbolKind::Cancelled => "✗",
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SymbolKind {
    Running,
    Ok,
    Failed,
    Cancelled,
}

pub(crate) fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    app.term_width = area.width;
    app.term_height = area.height;
    let transcript = app.prepare_transcript();
    let content_w = area.width;
    let dock = Dock::new(app);
    let bottom_h = 1.min(area.height);
    let above = area.height.saturating_sub(bottom_h);
    let dock_h = dock.height(content_w, transcript.lines.len()).min(above);
    let transcript_h = above.saturating_sub(dock_h);
    // 对话记录与 Dock 共享 statusline 之上的高度：内容不足时 Dock 紧跟最后一行，
    // 其下留空；填满后停在 statusline 之上。viewport 仍按可用高度 `transcript_h` 计算。
    let remaining = transcript.lines.len().saturating_sub(app.viewport.scroll());
    let shown = transcript_h.min(u16::try_from(remaining).unwrap_or(u16::MAX));

    let dock_y = area.y.saturating_add(shown);
    let bottom_y = area.y.saturating_add(above);
    draw_transcript(
        frame,
        app,
        Rect::new(area.x, area.y, area.width, shown),
        content_w,
        &transcript,
    );
    dock.render(frame, Rect::new(area.x, dock_y, area.width, dock_h));
    if bottom_h > 0 {
        statusline::render(
            frame,
            app,
            browse_hint(app, &transcript),
            Rect::new(area.x, bottom_y, area.width, bottom_h),
        );
    }
}

/// 焦点在对话记录且不在编辑时，光标所在位置能做什么；显示在 statusline 的翻看提示位置。
fn browse_hint(app: &App, transcript: &Transcript) -> Option<&'static str> {
    let Focus::Transcript(cursor) = app.focus else {
        return None;
    };
    if app.drafts.is_editing() {
        None
    } else if transcript.comment_navigation(cursor).is_some() {
        Some("Enter 评论")
    } else if app.drafts.has_draft(cursor.block.id) {
        Some("Enter 编辑 · Delete 删除")
    } else {
        Some("此处不可评论")
    }
}

/// One source of truth for transcript rendering and viewport row counts.
pub(crate) struct Transcript {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) owners: Vec<BlockPosition>,
    pub(crate) editor_cursor: Option<(usize, usize)>,
    /// 编辑器折行宽度；与 `editor_cursor` 同时设置。
    editor_width: Option<u16>,
    anchors: Vec<(usize, crate::comment::Anchor, usize)>,
    ending_items: std::collections::HashMap<crate::comment::Location, usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockPosition {
    pub(crate) id: crate::blocks::BlockId,
    pub(crate) row: usize,
}

#[cfg(test)]
pub(crate) fn transcript_lines(app: &App, content_w: u16) -> Vec<Line<'static>> {
    render_transcript(app, content_w).lines
}

fn input_title(channel: Option<&lattice_local::Channel>) -> String {
    match channel {
        Some(ch) if ch.as_str() != "tui" => format!("USER · {ch}"),
        _ => "USER".to_owned(),
    }
}

fn short_sha256(bytes: &[u8; 32]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn format_context_edit(edit: &lattice_local::ContextEdit) -> String {
    match edit {
        lattice_local::ContextEdit::OmitNode { node } => format!("• 移出节点 @{}", node.0),
        lattice_local::ContextEdit::ReplaceInput { node, message } => {
            let mut text_bytes = 0usize;
            let mut image_count = 0usize;
            for part in &message.as_message().parts {
                match &part.semantic {
                    lattice_local::MessageSemantic::Text { text } => {
                        text_bytes = text_bytes.saturating_add(text.len());
                    }
                    lattice_local::MessageSemantic::Image { .. } => {
                        image_count = image_count.saturating_add(1);
                    }
                    lattice_local::MessageSemantic::Reasoning { .. }
                    | lattice_local::MessageSemantic::ToolCall { .. } => {}
                }
            }
            match (text_bytes > 0, image_count > 0) {
                (true, true) => {
                    format!(
                        "• 替换输入 @{}（文本 {} B，图片 {} 张）",
                        node.0, text_bytes, image_count
                    )
                }
                (true, false) => format!("• 替换输入 @{}（文本 {} B）", node.0, text_bytes),
                (false, true) => format!("• 替换输入 @{}（图片 {} 张）", node.0, image_count),
                (false, false) => format!("• 替换输入 @{}", node.0),
            }
        }
        lattice_local::ContextEdit::ReplaceStep { node, text } => {
            format!("• 替换步骤 @{}（文本 {} B）", node.0, text.as_str().len())
        }
        lattice_local::ContextEdit::OmitInvocation { invocation } => {
            format!("• 移出工具调用 {invocation}")
        }
        lattice_local::ContextEdit::ReplaceToolResult { invocation, text } => {
            format!(
                "• 替换工具结果 {invocation}（文本 {} B）",
                text.as_str().len()
            )
        }
        lattice_local::ContextEdit::StripReasoning { node } => {
            format!("• 剥离推理内容 @{}", node.0)
        }
        lattice_local::ContextEdit::ReplaceImage {
            node,
            image,
            text: None,
        } => {
            format!(
                "• 移出图片 @{}（{} · {}）",
                node.0,
                image.media_type.extension(),
                short_sha256(&image.sha256)
            )
        }
        lattice_local::ContextEdit::ReplaceImage {
            node,
            image,
            text: Some(text),
        } => {
            format!(
                "• 替换图片为文本 @{}（{} · {} → {} B）",
                node.0,
                image.media_type.extension(),
                short_sha256(&image.sha256),
                text.as_str().len()
            )
        }
    }
}

pub(crate) fn render_transcript(app: &App, content_w: u16) -> Transcript {
    let mut lines = Vec::new();
    let mut owners = Vec::new();
    let mut anchors = Vec::new();
    let mut ending_items = std::collections::HashMap::new();
    let mut cache = app.markdown_cache.borrow_mut();
    let mut assistant_header = false;
    let mut agent: Option<&str> = None;
    let mut turn: Option<lattice_local::TurnId> = None;
    let mut turn_node: Option<lattice_local::NodeId> = None;
    let mut input_header: Option<(lattice_local::NodeId, &lattice_local::Channel)> = None;
    // 已经过的各轮首步节点与 agent，供被别的 USER/CONTEXT 块隔开的步骤重画标题线。
    let mut turns = std::collections::HashMap::new();
    if let Some((id, banner)) = &app.banner {
        for text in banner {
            lines.extend(body(text, content_w, role_style(Role::DimMeta)));
        }
        owners.extend((0..lines.len()).map(|row| BlockPosition { id: *id, row }));
    }
    for entry in &app.blocks.entries {
        let block = &entry.block;
        let start = lines.len();
        match block {
            Block::Input { node, channel } => {
                input_header = Some((*node, channel));
                turn = None;
                turn_node = None;
                agent = None;
            }
            Block::ContextOp { node, op } => {
                turn = None;
                turn_node = None;
                agent = None;
                assistant_header = false;
                let title = format!("CONTEXT · {}", op.channel());
                transcript_title(&mut lines, &title, Role::DimMeta, Some(*node), content_w);
                for edit in op.edits() {
                    let summary = format_context_edit(edit);
                    lines.extend(body(&summary, content_w, role_style(Role::DimMeta)));
                }
            }
            // 助手段标题线在这一轮第一个 Step 条目之前；其后的步骤沿用它。若中间隔开了别的 USER/CONTEXT 块，
            // 另起标题线，不显得挂在那个块之下。
            Block::Step {
                node,
                key,
                agent: step_agent,
            } => {
                if let Some(name) = step_agent.as_deref() {
                    turns.insert(key.turn_id, (*node, name));
                }
                if turn != Some(key.turn_id) {
                    turn = None;
                    turn_node = None;
                    if let Some(&(start_node, name)) = turns.get(&key.turn_id) {
                        turn = Some(key.turn_id);
                        turn_node = Some(start_node);
                        agent = Some(name);
                        assistant_header = false;
                        ensure_assistant_header(
                            &mut lines,
                            &mut assistant_header,
                            agent,
                            turn_node,
                            content_w,
                        );
                    }
                } else {
                    if let Some(&(start_node, name)) = turns.get(&key.turn_id) {
                        turn_node = Some(start_node);
                        agent = Some(name);
                    }
                    if key.ordinal == 0 {
                        ensure_assistant_header(
                            &mut lines,
                            &mut assistant_header,
                            agent,
                            turn_node,
                            content_w,
                        );
                    }
                }
            }
            Block::User(text) => {
                let (node, channel) = input_header
                    .take()
                    .map_or((None, None), |(n, ch)| (Some(n), Some(ch)));
                let title = input_title(channel);
                transcript_title(&mut lines, &title, Role::User, node, content_w);
                lines.extend(
                    cache
                        .render(text, content_w)
                        .iter()
                        .map(|row| row.line.clone()),
                );
                assistant_header = false;
            }
            Block::SentComments(comments) => {
                let (node, channel) = input_header
                    .take()
                    .map_or((None, None), |(n, ch)| (Some(n), Some(ch)));
                let title = input_title(channel);
                transcript_title(&mut lines, &title, Role::User, node, content_w);
                comments::render_sent_cards(&mut lines, comments, content_w);
                assistant_header = false;
            }
            Block::HistoryAssistant(text) => {
                if !text.text.is_empty() {
                    ensure_assistant_header(
                        &mut lines,
                        &mut assistant_header,
                        agent,
                        turn_node,
                        content_w,
                    );
                    let rendered = cache.render(&text.text, content_w);
                    if app.turn_closed(text.fragment.turn) {
                        for (index, row) in rendered.iter().enumerate() {
                            let at = lines.len().saturating_add(index);
                            if let Some(element) = &row.element
                                && let Some(anchor) = text.anchor(element.range.clone())
                            {
                                anchors.push((at, anchor, element.indent));
                            }
                            for range in &row.ending_items {
                                ending_items.insert(
                                    crate::comment::Location {
                                        fragment: text.fragment.clone(),
                                        range: range.clone(),
                                    },
                                    at,
                                );
                            }
                        }
                    }
                    lines.extend(rendered.iter().map(|row| row.line.clone()));
                }
            }
            Block::Assistant(text) if text.is_empty() => {}
            Block::Assistant(text) => {
                ensure_assistant_header(
                    &mut lines,
                    &mut assistant_header,
                    agent,
                    turn_node,
                    content_w,
                );
                lines.extend(
                    cache
                        .render(text, content_w)
                        .iter()
                        .map(|row| row.line.clone()),
                );
            }
            Block::Tool {
                name,
                arguments,
                state,
                subcalls,
                ..
            } => {
                ensure_assistant_header(
                    &mut lines,
                    &mut assistant_header,
                    agent,
                    turn_node,
                    content_w,
                );
                lines.extend(tool_lines(name, arguments, state, content_w));
                for call in subcalls {
                    lines.extend(subcall_lines(call, content_w));
                }
            }
            Block::Status(status) => {
                // Dock 暂驻的那一条不在对话记录重复显示；释放或被顶掉后在原本的
                // 时间位置出现。行数统计与 viewport 同用过滤结果。
                if app.dock.parks(entry.id, status) {
                    continue;
                }
                // 只有本轮的结局属于助手段；其余状态消息不带标题线。
                let in_segment = status
                    .closing
                    .as_ref()
                    .is_some_and(|(id, _)| turn == Some(*id));
                if in_segment {
                    ensure_assistant_header(
                        &mut lines,
                        &mut assistant_header,
                        agent,
                        turn_node,
                        content_w,
                    );
                }
                lines.extend(body(
                    &status_text(status),
                    content_w,
                    role_style(status_role(status, in_segment)),
                ));
            }
        }
        owners.extend((start..lines.len()).map(|row| BlockPosition {
            id: entry.id,
            row: row.saturating_sub(start),
        }));
    }
    let wait_start = lines.len();
    if let Some(wait_text) = app.submission_wait_text() {
        separate(&mut lines);
        let text = format!("{} {wait_text}", symbol(SymbolKind::Running));
        lines.extend(body(&text, content_w, role_style(Role::DimMeta)));
        owners.extend((wait_start..lines.len()).map(|row| BlockPosition {
            id: crate::blocks::BlockId::SubmissionWait,
            row: row.saturating_sub(wait_start),
        }));
    }
    cache.finish_render();
    let mut transcript = Transcript {
        lines,
        owners,
        editor_width: None,
        editor_cursor: None,
        anchors,
        ending_items,
    };
    comments::attach(app, &mut transcript, wait_start, content_w);
    transcript
}

fn separate(lines: &mut Vec<Line<'static>>) {
    let last_has_text = lines.last().is_some_and(|line| {
        line.spans
            .iter()
            .any(|span| !span.content.trim().is_empty())
    });
    if last_has_text {
        lines.push(Line::default());
    }
}

fn transcript_title(
    lines: &mut Vec<Line<'static>>,
    title: &str,
    role: Role,
    node: Option<lattice_local::NodeId>,
    content_w: u16,
) {
    separate(lines);
    let right = node
        .map(|id| format!("@{}", id.0))
        .into_iter()
        .collect::<Vec<_>>();
    lines.push(title_line(title, role, &right, usize::from(content_w)));
}

/// 助手段标题线在所属轮次首个 Step 节点之前输出，右端标注 `@<node>`。
fn ensure_assistant_header(
    lines: &mut Vec<Line<'static>>,
    shown: &mut bool,
    agent: Option<&str>,
    node: Option<lattice_local::NodeId>,
    content_w: u16,
) {
    if !*shown && let (Some(agent), Some(node)) = (agent, node) {
        transcript_title(lines, agent, Role::Assistant, Some(node), content_w);
        *shown = true;
    }
}

fn body(text: &str, content_w: u16, style: Style) -> Vec<Line<'static>> {
    wrapping::wrap(
        vec![Span::styled(
            wrapping::expand_tabs(text).into_owned(),
            style,
        )],
        usize::from(content_w),
    )
}

/// 失败行以展开指示 `▾` 开头，占前两列；续行与错误详情对齐到指示之后。
fn tool_heading(spans: Vec<Span<'static>>, content_w: u16) -> Vec<Line<'static>> {
    let fold = Span::styled("▾ ", role_style(Role::DimMeta));
    hanging(
        wrapping::wrap(spans, usize::from(content_w.saturating_sub(2))),
        Some(fold),
    )
}

fn hanging(lines: Vec<Line<'static>>, first: Option<Span<'static>>) -> Vec<Line<'static>> {
    let mut first = first;
    lines
        .into_iter()
        .map(|mut line| {
            line.spans
                .insert(0, first.take().unwrap_or_else(|| Span::raw("  ")));
            line
        })
        .collect()
}

fn subcall_lines(call: &crate::app::Subcall, content_w: u16) -> Vec<Line<'static>> {
    use lattice_local::IncompleteReason;
    let width = content_w.saturating_sub(2);
    let mut lines = tool_lines(&call.name, &call.arguments, &call.state, width);
    let mut detail = |text: &str| {
        lines.extend(hanging(
            body(text, width.saturating_sub(2), role_style(Role::DimMeta)),
            None,
        ));
    };
    for (action, target) in &call.changes {
        detail(&format!("{action} {target}"));
    }
    if let Some(reason) = call.incomplete {
        detail(match reason {
            IncompleteReason::Indeterminate => "外部效果未确认",
            IncompleteReason::Truncated => "外部效果已截断，未列出其余项",
            IncompleteReason::Unavailable => "外部效果不可用",
        });
    }
    hanging(lines, None)
}

/// 工具行：`<工具名> <参数> · <状态>`。参数是单行 JSON，按留给它的宽度截断并以 `…` 结尾，
/// 工具名与状态完整保留；放不下一个字符时省略参数。
fn tool_lines(
    name: &str,
    arguments: &str,
    state: &ToolState,
    content_w: u16,
) -> Vec<Line<'static>> {
    let dim = role_style(Role::DimMeta);
    let err = role_style(Role::ToolErr);
    let (marker, suffix) = match state {
        ToolState::Cancelled => (None, " · 已取消".to_owned()),
        ToolState::Deadline => (None, " · 已超时".to_owned()),
        ToolState::Running => (None, " · 运行中".to_owned()),
        ToolState::Unknown => (None, " · 观察结果未知".to_owned()),
        ToolState::Unavailable { outcome } => (None, format!(" · {outcome}；结果材料不可用")),
        ToolState::Ok { output_len } => (
            Some((symbol(SymbolKind::Ok), Role::ToolOk)),
            format!(" · {output_len} B"),
        ),
        ToolState::Failed { .. } => (
            Some((symbol(SymbolKind::Failed), Role::ToolErr)),
            String::new(),
        ),
    };
    // 失败行带展开指示 `▾ `，占两列。
    let lead = match (state, marker) {
        (ToolState::Failed { .. }, Some((symbol, _))) => 2 + display_width(symbol) + 1,
        (_, Some((symbol, _))) => display_width(symbol) + 1,
        (_, None) => 0,
    };
    let room = usize::from(content_w)
        .saturating_sub(lead + display_width(name) + display_width(&suffix) + 1);
    let shown_arguments = if arguments.is_empty() || room < 2 {
        String::new()
    } else if display_width(arguments) <= room {
        format!(" {arguments}")
    } else {
        format!(" {}…", truncate_display(arguments, room - 1))
    };
    let summary = format!("{name}{shown_arguments}{suffix}");
    match (state, marker) {
        (ToolState::Failed { error, .. }, Some((symbol, role))) => {
            let mut lines = tool_heading(
                vec![
                    Span::styled(symbol, role_style(role)),
                    Span::styled(format!(" {summary}"), dim),
                ],
                content_w,
            );
            if let Some(error) = error {
                lines.extend(hanging(body(error, content_w.saturating_sub(2), err), None));
            }
            lines
        }
        (_, Some((symbol, role))) => wrapping::wrap(
            vec![
                Span::styled(symbol, role_style(role)),
                Span::styled(format!(" {summary}"), dim),
            ],
            usize::from(content_w),
        ),
        (_, None) => body(&summary, content_w, dim),
    }
}

/// 状态消息的显示文字，对话记录与 Dock 共用；结局消息在行首加结局符号。
fn status_text(status: &Status) -> String {
    match &status.closing {
        Some((_, outcome)) => format!(
            "{} {}",
            symbol(match outcome {
                PublicTurnOutcome::Completed => SymbolKind::Ok,
                PublicTurnOutcome::Failed => SymbolKind::Failed,
                PublicTurnOutcome::Cancelled => SymbolKind::Cancelled,
            }),
            status.text
        ),
        None => status.text.clone(),
    }
}

/// 对话记录中状态行的前景：无提示的完成（Info）用 ToolOk，Error 用 ToolErr，
/// 其余（含释放后的 Warn 完成结局）用 DimMeta；序号未知的结局不属于助手段，保持暗色。
fn status_role(status: &Status, in_segment: bool) -> Role {
    match (&status.closing, &status.level) {
        (Some(_), _) if !in_segment => Role::DimMeta,
        (Some((_, PublicTurnOutcome::Completed)), NoticeLevel::Info) => Role::ToolOk,
        (_, NoticeLevel::Error) => Role::ToolErr,
        (_, NoticeLevel::Info | NoticeLevel::Warn) => Role::DimMeta,
    }
}

/// 同一投影同时提供折行文字、光标与视觉行移动的源字符位置。
struct InputVisual {
    lines: Vec<String>,
    positions: Vec<((usize, usize), (usize, usize))>,
    cursor: (usize, usize),
}

impl InputVisual {
    fn new(input: &InputBuffer, content_w: u16) -> Self {
        let width = usize::from(content_w.max(1));
        let mut visual = Self {
            lines: Vec::new(),
            positions: Vec::new(),
            cursor: (0, 0),
        };
        let mut image_ordinal = 0usize;
        for (source_row, line) in input.lines.iter().enumerate() {
            visual.lines.push(String::new());
            let mut col = 0usize;
            let mut source_col = 0usize;
            for part in line {
                match part {
                    lattice_local::UserInputPart::Text { text } => {
                        for ch in text.chars() {
                            let cells = UnicodeWidthChar::width(ch).unwrap_or(0);
                            if col > 0 && col.saturating_add(cells) > width {
                                visual.lines.push(String::new());
                                col = 0;
                            }
                            visual.record((source_row, source_col), col, input.cursor);
                            visual.lines.last_mut().expect("当前视觉行").push(ch);
                            col = col.saturating_add(cells);
                            source_col = source_col.saturating_add(1);
                        }
                    }
                    lattice_local::UserInputPart::Image { image } => {
                        image_ordinal = image_ordinal.saturating_add(1);
                        let ordinal = std::num::NonZeroUsize::new(image_ordinal)
                            .expect("图片序号从 1 开始递增，必定非零");
                        let marker = lattice_local::format_image_marker(ordinal, &image.meta);
                        let marker_cells = display_width(&marker);
                        if col > 0 && col.saturating_add(marker_cells) > width {
                            visual.lines.push(String::new());
                            col = 0;
                        }
                        visual.record((source_row, source_col), col, input.cursor);
                        for ch in marker.chars() {
                            let cells = UnicodeWidthChar::width(ch).unwrap_or(0);
                            if col > 0 && col.saturating_add(cells) > width {
                                visual.lines.push(String::new());
                                col = 0;
                            }
                            visual.lines.last_mut().expect("当前视觉行").push(ch);
                            col = col.saturating_add(cells);
                        }
                        source_col = source_col.saturating_add(1);
                    }
                }
            }
            // 行尾占满时为插入光标保留下一行，与绘制和移动使用同一映射。
            if col >= width {
                visual.lines.push(String::new());
                col = 0;
            }
            visual.record((source_row, source_col), col, input.cursor);
        }
        visual
    }

    fn record(&mut self, source: (usize, usize), col: usize, cursor: (usize, usize)) {
        let position = (self.lines.len().saturating_sub(1), col);
        self.positions.push((source, position));
        if source == cursor {
            self.cursor = position;
        }
    }
}

pub(crate) fn input_visual(input: &InputBuffer, content_w: u16) -> (Vec<String>, usize, usize) {
    let visual = InputVisual::new(input, content_w);
    (visual.lines, visual.cursor.0, visual.cursor.1)
}

pub(crate) fn input_cursor(input: &InputBuffer, content_w: u16) -> (usize, usize) {
    InputVisual::new(input, content_w).cursor
}

pub(crate) fn move_input_vertical(input: &mut InputBuffer, content_w: u16, down: bool) {
    let visual = InputVisual::new(input, content_w);
    let (row, col) = visual.cursor;
    let target = if down {
        row.checked_add(1)
    } else {
        row.checked_sub(1)
    };
    let Some(target) = target.filter(|target| *target < visual.lines.len()) else {
        return;
    };
    if let Some((source, _)) = visual
        .positions
        .iter()
        .rev()
        .find(|(_, (r, c))| *r == target && *c <= col)
    {
        input.cursor = *source;
    }
}

fn draw_transcript(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    content_w: u16,
    transcript: &Transcript,
) {
    let lines = &transcript.lines;
    let start = app.viewport.scroll().min(lines.len());
    let end = start
        .saturating_add(usize::from(area.height))
        .min(lines.len());
    frame.render_widget(Paragraph::new(lines[start..end].to_vec()), area);
    let cursor = transcript.editor_cursor.or_else(|| match &app.focus {
        Focus::Transcript(cursor) => Some((cursor.row, cursor.column(lines, content_w))),
        Focus::Dock => None,
    });
    if let Some((row, col)) = cursor
        && (start..end).contains(&row)
        && content_w > 0
    {
        let x = u16::try_from(col).unwrap_or(u16::MAX);
        let y = row.saturating_sub(start) as u16;
        if x < area.width {
            frame.set_cursor_position((area.x.saturating_add(x), area.y.saturating_add(y)));
        }
    }
}

fn joined_width<'a>(parts: impl Iterator<Item = &'a str>) -> usize {
    let parts = parts.collect::<Vec<_>>();
    parts
        .iter()
        .fold(0usize, |width, part| {
            width.saturating_add(display_width(part))
        })
        .saturating_add(parts.len().saturating_sub(1).saturating_mul(3))
}

/// statusline 的运行状态字段：三字状态，运行中的状态后接已运行秒数。
fn activity_text(app: &App) -> String {
    let activity = app.activity();
    let label = match activity {
        Activity::Ready => "已就绪",
        Activity::Waiting => "等待中",
        Activity::Generating => "生成中",
        Activity::Calling => "调用中",
        Activity::Retrying => "重试中",
        Activity::Cancelling => "取消中",
        Activity::Offline => "已离线",
    };
    match (activity, app.elapsed_secs) {
        (Activity::Ready | Activity::Offline, _) | (_, None) => label.into(),
        (_, Some(secs)) => format!("{label} {secs}s"),
    }
}

/// 运行类状态与取消中各有一色，已就绪与已离线与 statusline 文字同色。
fn activity_style(activity: Activity) -> Style {
    let palette = crate::theme::palette();
    let color = match activity {
        Activity::Waiting | Activity::Generating | Activity::Calling | Activity::Retrying => {
            palette.status_running
        }
        Activity::Cancelling => palette.status_cancel,
        Activity::Ready | Activity::Offline => palette.status_fg,
    };
    Style::default().fg(color)
}

fn ctrl_c_visible(app: &App) -> bool {
    app.last_ctrl_c
        .is_some_and(|then| then.elapsed() <= CTRL_C_WINDOW)
}

fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// 标题线从行首画到 `width`。
pub(crate) fn title_line(title: &str, role: Role, right: &[String], width: usize) -> Line<'static> {
    let dim = role_style(Role::DimMeta);
    if width < 5 {
        return Line::from(Span::styled("─".repeat(width), dim));
    }
    let mut right = right;
    while !right.is_empty()
        && 9usize
            .saturating_add(display_width(title))
            .saturating_add(joined_width(right.iter().map(String::as_str)))
            > width
    {
        right = &right[1..];
    }
    let title = truncate_display(title, width.saturating_sub(5));
    let mut spans = vec![
        Span::styled("── ", dim),
        Span::styled(
            title.clone(),
            role_style(role).add_modifier(ratatui::style::Modifier::BOLD),
        ),
        Span::styled(" ", dim),
    ];
    let remaining = width.saturating_sub(4usize.saturating_add(display_width(&title)));
    if right.is_empty() {
        spans.push(Span::styled("─".repeat(remaining), dim));
    } else {
        let right = right.join(" · ");
        spans.push(Span::styled(
            "─".repeat(remaining.saturating_sub(display_width(&right).saturating_add(4))),
            dim,
        ));
        spans.push(Span::styled(format!(" {right} ──"), dim));
    }
    Line::from(spans)
}

fn truncate_display(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut used = 0usize;
    text.chars()
        .take_while(|ch| {
            let next = used.saturating_add(UnicodeWidthChar::width(*ch).unwrap_or(0));
            if next > width {
                false
            } else {
                used = next;
                true
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, Block, Status};
    use crate::session::SessionContext;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn closing_status_role_respects_notice_level_and_segment() {
        let turn = lattice_local::new_turn_id();
        for (outcome, level, in_segment, expected) in [
            (
                PublicTurnOutcome::Completed,
                NoticeLevel::Info,
                true,
                Role::ToolOk,
            ),
            (
                PublicTurnOutcome::Completed,
                NoticeLevel::Info,
                false,
                Role::DimMeta,
            ),
            (
                PublicTurnOutcome::Completed,
                NoticeLevel::Warn,
                true,
                Role::DimMeta,
            ),
            (
                PublicTurnOutcome::Completed,
                NoticeLevel::Warn,
                false,
                Role::DimMeta,
            ),
            (
                PublicTurnOutcome::Failed,
                NoticeLevel::Error,
                true,
                Role::ToolErr,
            ),
            (
                PublicTurnOutcome::Failed,
                NoticeLevel::Error,
                false,
                Role::DimMeta,
            ),
        ] {
            let status = Status {
                level,
                text: String::new(),
                closing: Some((turn, outcome)),
            };
            assert_eq!(status_role(&status, in_segment), expected);
        }
    }

    pub(super) fn test_app() -> App {
        let session_id =
            lattice_local::SessionId::parse("11111111111141118111111111111111").unwrap();
        App::new(
            SessionContext {
                session_id,
                initial_head: lattice_local::SessionHead {
                    session_id,
                    position: lattice_local::NodeId(0),
                    agent: "unused".into(),
                    model: None,
                    provider: None,
                    effort: None,
                    node_names: vec![],
                    settings_version: serde_json::from_value(serde_json::json!("11".repeat(32)))
                        .unwrap(),
                    turn_id: None,
                    owner: false,
                    diagnostic: None,
                    path_replaced: false,
                    has_older: None,
                },
                initial_adjustment: None,
            },
            false,
            std::path::Path::new("/nonexistent-tui-test-history"),
            std::path::PathBuf::from("/nonexistent-tui-test-workspace"),
        )
    }

    #[test]
    fn wide_frame_uses_full_width_without_sidebar() -> anyhow::Result<()> {
        let mut app = test_app();
        app.show_banner();
        app.input.set_text("typed");
        let mut terminal = Terminal::new(TestBackend::new(176, 50))?;
        terminal.draw(|frame| draw(frame, &mut app))?;
        let buffer = terminal.backend().buffer();
        // 右上角保持默认终端背景，不再铺侧栏底色。
        assert_eq!(buffer[(175, 0)].bg, Color::Reset, "宽屏不应渲染右侧栏");
        // 输入区标题线铺满全部 176 列（横幅 6 行、空行 1 行，标题线在第 7 行）。
        assert_eq!(buffer[(0, 7)].symbol(), "─", "输入区标题线应从第 0 列开始");
        assert_eq!(buffer[(175, 7)].symbol(), "─", "输入区标题线应铺满终端宽度");
        // 底部 statusline 占满整行并铺 navy-11 底色。
        let surface_bg = crate::theme::DARK.status_bg;
        assert_eq!(buffer[(0, 49)].bg, surface_bg, "statusline 左端应铺底色");
        assert_eq!(
            buffer[(175, 49)].bg,
            surface_bg,
            "statusline 应铺满终端宽度"
        );
        Ok(())
    }

    #[test]
    fn all_frame_shapes_draw_without_panic() -> anyhow::Result<()> {
        for (width, height) in [
            (0, 0),
            (0, 1),
            (1, 0),
            (1, 1),
            (7, 3),
            (56, 47),
            (80, 24),
            (115, 47),
            (176, 50),
        ] {
            let mut app = test_app();
            app.term_width = width;
            app.term_height = height;
            app.show_banner();
            app.blocks.push(Block::Status(Status {
                level: NoticeLevel::Info,
                text: "hello".into(),
                closing: None,
            }));
            app.input.set_text("typed");
            let mut terminal = Terminal::new(TestBackend::new(width, height))?;
            terminal.draw(|frame| draw(frame, &mut app))?;
        }
        Ok(())
    }

    #[test]
    fn dock_module_frames_draw_without_panic() -> anyhow::Result<()> {
        for (width, height) in [(1, 1), (7, 3), (80, 24), (176, 50)] {
            for top in ["warn", "error", "panel"] {
                let mut app = test_app();
                app.input.set_text("draft");
                match top {
                    "panel" => app.dock.open_panel(Panel::Help(vec![
                        "/help  显示本帮助".into(),
                        "Enter  提交".into(),
                    ])),
                    level => {
                        let status = Status {
                            level: if level == "warn" {
                                NoticeLevel::Warn
                            } else {
                                NoticeLevel::Error
                            },
                            text: "第 3 次请求失败，250 ms 后重试：retrying\npermission denied"
                                .into(),
                            closing: None,
                        };
                        let entry = app.blocks.identify(Block::Status(status.clone()));
                        app.dock.offer(entry.id, &status);
                        app.blocks.entries.push(entry);
                    }
                }
                let mut terminal = Terminal::new(TestBackend::new(width, height))?;
                terminal.draw(|frame| draw(frame, &mut app))?;
            }
        }
        Ok(())
    }

    #[test]
    fn image_marker_wraps_as_atomic_unit_and_places_cursor_at_edges() -> anyhow::Result<()> {
        let pending = crate::input::PendingImage {
            meta: lattice_local::ImageRef {
                sha256: [0x33; 32],
                media_type: lattice_local::ImageMediaType::Png,
                byte_length: 2048,
            },
            source: crate::input::ImageSource::File(std::path::PathBuf::from("demo.png")),
        };
        let marker = lattice_local::format_image_marker(
            std::num::NonZeroUsize::new(1).expect("非零序号"),
            &pending.meta,
        );
        let w = display_width(&marker);
        let content_w = u16::try_from(w + 1).expect("标记宽度加一可放入 u16");

        let mut app = test_app();
        app.term_width = content_w;
        app.term_height = 10;
        app.input.insert_char('中');
        app.input.insert_image(pending);

        let (lines, row_after, col_after) = input_visual(&app.input, content_w);
        assert_eq!(
            lines,
            vec!["中".to_owned(), marker],
            "图片前有双宽字符且行宽为 W+1 时，标记应整体换到下一行"
        );
        assert_eq!(
            (row_after, col_after),
            (1, w),
            "标记后的光标应停在第二行标记右端"
        );

        let mut terminal = Terminal::new(TestBackend::new(content_w, 10))?;
        terminal.draw(|frame| draw(frame, &mut app))?;
        let after_pos = terminal.get_cursor_position()?;
        assert_eq!(
            after_pos.x,
            u16::try_from(w).expect("光标列可放入 u16"),
            "终端光标在标记后应位于第 W 列"
        );

        app.input.move_left();
        assert_eq!(
            input_cursor(&app.input, content_w),
            (1, 0),
            "标记前的光标应停在第二行标记起点"
        );
        terminal.draw(|frame| draw(frame, &mut app))?;
        let before_pos = terminal.get_cursor_position()?;
        assert_eq!(before_pos.x, 0, "终端光标在标记前应位于第二行第 0 列");
        assert_eq!(before_pos.y, after_pos.y, "标记前后的光标应位于同一视觉行");
        Ok(())
    }

    #[test]
    fn transcript_image_markers_wrap_whole_while_plain_spaces_still_break() {
        let pending = crate::input::PendingImage {
            meta: lattice_local::ImageRef {
                sha256: [0x44; 32],
                media_type: lattice_local::ImageMediaType::Png,
                byte_length: 2048,
            },
            source: crate::input::ImageSource::File(std::path::PathBuf::from("wrap.png")),
        };
        let nbsp_marker =
            crate::session::format_user_parts([crate::session::UserPartRef::Image(&pending.meta)]);
        let rendered = crate::session::format_user_parts([
            crate::session::UserPartRef::Text("前缀"),
            crate::session::UserPartRef::Image(&pending.meta),
        ]);
        let tight_width =
            u16::try_from(display_width(&rendered).saturating_sub(1)).expect("宽度可放入 u16");

        let mut app = test_app();
        app.blocks.push(Block::User(rendered));
        let plain_marker = lattice_local::format_image_marker(
            std::num::NonZeroUsize::new(1).expect("非零序号"),
            &pending.meta,
        );
        app.blocks.push(Block::User(format!("前缀 {plain_marker}")));

        let lines: Vec<String> = transcript_lines(&app, tight_width)
            .into_iter()
            .map(|line| line.to_string())
            .collect();
        assert_eq!(
            &lines[1..3],
            &["前缀".to_owned(), nbsp_marker],
            "对话记录中含 U+00A0 的图片标记在恰好放不下时应整体换到下一行：{lines:#?}"
        );
        assert_eq!(
            &lines[5..7],
            &["前缀 [IMAGE 1 · png · 2".to_owned(), "KiB]".to_owned()],
            "普通空格的分词断行规则应保持不变：{lines:#?}"
        );
    }
}
