// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Starlark 脚本包裹、解析、静态检查、求值、诊断映射与修复提示。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use serde_json::Value;
use starlark::PrintHandler;
use starlark::environment::Module;
use starlark::eval::{BeforeStmtFunc, Evaluator};
use starlark::syntax::{AstModule, Dialect};
use starlark::typing::AstModuleTypecheck as _;
use starlark_syntax::call_stack::CallStack;
use starlark_syntax::codemap::{CodeMap, FileSpan, Pos, ResolvedPos, ResolvedSpan, Span};
use starlark_syntax::frame::Frame;
use starlark_syntax::lexer::{Lexer, Token};
use starlark_syntax::span_display::span_display;

use crate::{globals, mounts::Pipe};
use lattice_cxp::{
    ToolError,
    act::{ActContent, ActMount},
};
use std::io::{Read, Write};

/// 包裹用户脚本的保留入口函数名（不以下划线开头，以便 `Module::get` 按公开符号读取）。
const ENTRY_FN: &str = "LATTICE_ACT_ENTRY__";

/// 诊断信息中的虚拟脚本文件名。
const SCRIPT_NAME: &str = "act.star";

/// 构造 `act` 使用的 Starlark 方言配置。
fn dialect() -> Dialect {
    Dialect {
        enable_top_level_stmt: true,
        enable_load: false,
        enable_f_strings: false,
        ..Dialect::Standard
    }
}

/// 解析、静态检查并在隔离的求值器中运行一段 Starlark 脚本。
pub(super) fn run(
    script: &str,
    mounts: &[ActMount],
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<ActContent, ToolError> {
    let dialect = dialect();
    let (wrapped, source) = WrappedScript::wrap(script, &dialect);
    let ast = AstModule::parse(SCRIPT_NAME, source, &dialect)
        .map_err(|e| wrapped.diagnostic("解析", &e, Some(&dialect)))?;
    let globals = globals::build_globals(mounts);
    let (errors, ..) = ast.clone().typecheck(&globals, &HashMap::new());
    if let Some(first) = errors.first() {
        return Err(wrapped.diagnostic("静态检查", first, None));
    }

    let printer = PrintBuffer(RefCell::new(String::new()));
    let mut pipe = Pipe::new(input, output);
    let value = Module::with_temp_heap(|module| {
        // 序列化时入口函数已退出。求值器先压入空帧，第二层才是入口，
        // 只记这一层的语句，避免把返回位置误报成嵌套调用里的最后一行。
        let last = Cell::new(None);
        let track = |span: starlark_syntax::codemap::FileSpanRef<'_>,
                     _: bool,
                     eval: &mut Evaluator<'_, '_, '_>| {
            if eval.call_stack_count() == 2 {
                last.set(Some(span.to_file_span()));
            }
        };
        let mut eval = Evaluator::new(&module);
        eval.before_stmt_for_dap(BeforeStmtFunc::Fn(&track));
        eval.extra_mut = Some(&mut pipe);
        eval.set_print_handler(&printer);
        let diagnostic = |e| wrapped.diagnostic("求值", &e, None);
        eval.eval_module(ast, &globals).map_err(diagnostic)?;
        let entry = module.get(ENTRY_FN).expect("入口函数应已定义");
        let value = eval.eval_function(entry, &[], &[]).map_err(diagnostic)?;
        let return_error = |detail| {
            let line = last
                .take()
                .map(|fs| wrapped.map_file_span(&fs).resolve_span().begin.line + 1);
            failure("求值", line, detail)
        };
        let value = value
            .to_json_value()
            .map_err(|e| return_error(format!("返回值无法编码为 JSON：{e}")))?;
        if !numbers_fit_f64(&value) {
            return Err(return_error("返回值含超出双精度浮点数范围的数".into()));
        }
        Ok(value)
    })?;
    Ok(ActContent {
        value,
        printed: printer.0.into_inner(),
    })
}

// starlark 启用了 serde_json 的任意精度数值，管道读方按协议只支持有限双精度范围。
fn numbers_fit_f64(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some(),
        Value::Array(items) => items.iter().all(numbers_fit_f64),
        Value::Object(fields) => fields.values().all(numbers_fit_f64),
        _ => true,
    }
}

fn failure(phase: &str, line: Option<usize>, detail: String) -> ToolError {
    const LIMIT: usize = 16_384;
    const MARK: &str = "…（已截断）";
    let mut message = match line {
        Some(n) => format!("{phase}失败（第 {n} 行）：{detail}"),
        None => format!("{phase}失败：{detail}"),
    };
    if message.len() > LIMIT {
        message.truncate(message.floor_char_boundary(LIMIT - MARK.len()));
        message.push_str(MARK);
    }
    ToolError::new("script_error", message)
}

struct PrintBuffer(RefCell<String>);

impl PrintHandler for PrintBuffer {
    fn println(&self, text: &str) -> starlark::Result<()> {
        let mut buf = self.0.borrow_mut();
        buf.push_str(text);
        buf.push('\n');
        Ok(())
    }
}

struct WrappedScript {
    orig_codemap: CodeMap,
    indented: Vec<bool>,
}

impl WrappedScript {
    fn wrap(script: &str, dialect: &Dialect) -> (Self, String) {
        let orig_codemap = CodeMap::new(SCRIPT_NAME.to_owned(), script.to_owned());
        let lines = script.split_inclusive('\n');
        let mut indented = vec![true; lines.clone().count()];
        let mut has_code = false;

        for item in Lexer::new(script, dialect, orig_codemap.clone()) {
            match item {
                Ok((start, token, end)) => match token {
                    Token::Comment(_) | Token::Newline | Token::Indent | Token::Dedent => {}
                    Token::String(_) | Token::Bytes(_) => {
                        has_code = true;
                        let span = Span::new(Pos::new(start as u32), Pos::new(end as u32));
                        mark_multiline_lines(orig_codemap.resolve_span(span), &mut indented);
                    }
                    _ => {
                        has_code = true;
                    }
                },
                Err(err) => {
                    has_code = true;
                    let e = err.into_error();
                    if let Some(fs) = e.span() {
                        mark_multiline_lines(fs.resolve_span(), &mut indented);
                    }
                    // 遇到首个词法错误即结束预扫描，避免 Lexer 在不前进位置重复报错。
                    break;
                }
            }
        }

        let mut source = String::with_capacity(script.len() + indented.len() * 4 + 40);
        source.push_str("def ");
        source.push_str(ENTRY_FN);
        source.push_str("():\n");

        if !has_code {
            source.push_str("    pass\n");
        } else {
            for (line, &add_indent) in lines.zip(&indented) {
                if add_indent {
                    source.push_str("    ");
                }
                source.push_str(line);
            }
            if !source.ends_with('\n') {
                source.push('\n');
            }
        }

        (
            Self {
                orig_codemap,
                indented,
            },
            source,
        )
    }

    fn diagnostic(&self, phase: &str, err: &starlark::Error, parse: Option<&Dialect>) -> ToolError {
        let mapped_span = err.span().map(|fs| self.map_file_span(fs));
        let line = mapped_span
            .as_ref()
            .map(|fs| fs.resolve_span().begin.line + 1);

        let frames: Vec<Frame> = err
            .call_stack()
            .frames
            .iter()
            .enumerate()
            .filter(|(idx, frame)| !(*idx == 0 && frame.name == ENTRY_FN))
            .map(|(_, frame)| Frame {
                name: frame.name.clone(),
                location: frame.location.as_ref().map(|loc| self.map_file_span(loc)),
            })
            .collect();

        let label = err.without_diagnostic().to_string();
        let stack = CallStack { frames };
        let display = span_display(mapped_span.as_ref().map(FileSpan::as_ref), &label, false);
        let mut detail = format!("{stack}{display}");
        if let Some(dialect) = parse
            && let Some(hint) = repair_hint(&self.orig_codemap, dialect, line)
        {
            if !detail.ends_with('\n') {
                detail.push('\n');
            }
            detail.push_str(hint);
        }
        failure(phase, line, detail)
    }

    fn map_file_span(&self, fs: &FileSpan) -> FileSpan {
        if fs.filename() != SCRIPT_NAME {
            return fs.clone();
        }
        let r = fs.resolve_span();
        let begin = self.map_pos(r.begin);
        let end = self.map_pos(r.end).max(begin);
        self.orig_codemap.file_span(Span::new(begin, end))
    }

    fn map_pos(&self, pos: ResolvedPos) -> Pos {
        if self.indented.is_empty() || pos.line == 0 {
            return Pos::new(0);
        }
        let (orig_line, orig_col) = if pos.line > self.indented.len() {
            (self.indented.len() - 1, usize::MAX)
        } else {
            let line = pos.line - 1;
            let col = if self.indented[line] {
                pos.column.saturating_sub(4)
            } else {
                pos.column
            };
            (line, col)
        };
        let line_span = self.orig_codemap.line_span(orig_line);
        let line_text = self.orig_codemap.source_span(line_span);
        let trimmed_len = line_text.trim_end_matches(['\r', '\n']).len();
        let byte_col = if orig_col == usize::MAX {
            trimmed_len
        } else {
            line_text[..trimmed_len]
                .char_indices()
                .nth(orig_col)
                .map_or(trimmed_len, |(idx, _)| idx)
        };
        Pos::new(line_span.begin().get() + byte_col as u32)
    }
}

fn mark_multiline_lines(span: ResolvedSpan, indented: &mut [bool]) {
    for flag in indented
        .iter_mut()
        .take(span.end.line + 1)
        .skip(span.begin.line + 1)
    {
        *flag = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Round,
    Square,
    Curly,
}

fn repair_hint(
    codemap: &CodeMap,
    dialect: &Dialect,
    diag_line: Option<usize>,
) -> Option<&'static str> {
    let err_line = diag_line?.checked_sub(1)?;
    let mut stack: Vec<(Bracket, bool)> = Vec::new();

    for res in Lexer::new(codemap.source(), dialect, codemap.clone()) {
        match res {
            Ok((start, token, _)) => match token {
                Token::OpeningRound => stack.push((Bracket::Round, false)),
                Token::OpeningSquare => stack.push((Bracket::Square, false)),
                Token::OpeningCurly => stack.push((Bracket::Curly, false)),
                Token::ClosingRound | Token::ClosingSquare | Token::ClosingCurly => {
                    stack.pop();
                }
                Token::Colon => {
                    if let Some((_, has_colon)) = stack.last_mut() {
                        *has_colon = true;
                    }
                }
                Token::For if codemap.find_line(Pos::new(start as u32)) == err_line => {
                    if let Some(&(bracket, has_colon)) = stack.last() {
                        match bracket {
                            Bracket::Round => {
                                return Some(
                                    "提示：Starlark 不支持无括号生成器，请改为 [x for x in xs]",
                                );
                            }
                            Bracket::Curly if !has_colon => {
                                return Some(
                                    "提示：Starlark 不支持花括号集合推导，请改为 set([x for x in xs])",
                                );
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            Err(err) => {
                let e = err.into_error();
                if let Some(fs) = e.span()
                    && fs.resolve_span().begin.line == err_line
                {
                    match fs.source_span() {
                        "import" | "from" => {
                            return Some(
                                "提示：Starlark 不支持 import，请直接使用已提供的全局名称",
                            );
                        }
                        "is" => {
                            return Some(
                                "提示：Starlark 不支持 `is`，与 None 比较请改为 `== None` 或 `!= None`",
                            );
                        }
                        _ => {}
                    }
                }
                // 遇到首个词法错误即结束扫描，先处理出错行保留字再退出，避免 Lexer 在原地循环。
                break;
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_cxp::{NodeName, RESERVED_NODE_NAMES};
    use serde_json::json;

    fn evaluate(script: &str) -> Result<ActContent, ToolError> {
        run(script, &[], &mut std::io::empty(), &mut Vec::new())
    }

    fn error(script: &str) -> String {
        let err = evaluate(script).unwrap_err();
        assert_eq!(err.code, "script_error");
        err.message
    }

    #[test]
    fn reserved_globals() {
        for name in globals::build_globals(&[]).names() {
            let name = name.as_str();
            assert!(RESERVED_NODE_NAMES.contains(&name), "未保留全局名 {name}");
            assert!(!matches!(name, "dir" | "getattr" | "hasattr" | "type"));
        }
        assert!(NodeName::parse(ENTRY_FN).is_err());
    }

    #[test]
    fn builtins() {
        let result = evaluate(
            r#"t = text("a\r\nb\nc\rd\ne")
return [
    t.grep("b|c", before = 1, after = 1),
    t.grep("a|d|e", after = 1),
    t.head(2).splitlines(True), t.tail(2),
    regex.match("a", "ba"), regex.match("a", "ab"),
    regex.findall("[0-9]+", "a12b34"),
    regex.replace("([0-9])", "<$1>", "a1b2"), sum([])
]"#,
        )
        .unwrap();
        assert_eq!(
            result.value,
            json!([
                "a\r\nb\nc\rd\n",
                "a\r\nb\nd\ne",
                ["a\r\n", "b\n"],
                "d\ne",
                false,
                true,
                ["12", "34"],
                "a<1>b<2>",
                0
            ])
        );
    }

    #[test]
    fn top_level_return_and_print() {
        let result = evaluate("print('甲')\nprint('乙')\nreturn '''首行\n  中间\n末行'''").unwrap();
        assert_eq!(
            result,
            ActContent {
                value: json!("首行\n  中间\n末行"),
                printed: "甲\n乙\n".into()
            }
        );
        assert_eq!(
            evaluate("x = 1").unwrap(),
            ActContent {
                value: json!(null),
                printed: String::new()
            }
        );
    }

    #[test]
    fn parse_errors() {
        for (line, hint) in [
            ("return any(i for i in [1])", "[x for x in xs]"),
            ("import json", "直接使用已提供的全局名称"),
            ("return x is None", "== None"),
            ("return {i for i in [1]}", "set([x for x in xs])"),
        ] {
            let msg = error(&format!("x = None\n{line}"));
            assert!(msg.starts_with("解析失败（第 2 行）"), "{msg}");
            assert_eq!(msg.matches("提示：").count(), 1);
            assert!(msg.lines().last().unwrap().contains(hint), "{msg}");
        }
        for script in ["load('a', 'b')", "return f'{1}'"] {
            let msg = error(script);
            assert!(msg.starts_with("解析失败"), "{msg}");
        }
    }

    #[test]
    fn checks_before_execution() {
        let msg = error("fail('哨兵')\nreturn absent");
        assert!(msg.starts_with("静态检查失败（第 2 行）"), "{msg}");
        assert!(msg.contains("absent") && !msg.contains("哨兵"), "{msg}");
    }

    #[test]
    fn evaluation_errors() {
        for script in ["def bad():\n    fail('出错')\nbad()", "x = 1\nreturn len"] {
            let msg = error(script);
            assert!(msg.starts_with("求值失败（第 2 行）"), "{msg}");
            assert!(!msg.contains(ENTRY_FN), "{msg}");
        }
    }

    #[test]
    fn rejects_return_numbers_outside_f64_range() {
        let msg = error("n = int('1' + '0' * 400)\nreturn {'values': [1, n]}");
        assert!(msg.starts_with("求值失败（第 2 行）"), "{msg}");
        assert!(msg.contains("返回值含超出双精度浮点数范围的数"), "{msg}");
    }

    #[test]
    fn truncates_at_character_boundary() {
        let msg = error("fail('长' * 20000)");
        assert!((16382..=16384).contains(&msg.len()));
        assert!(msg.ends_with("…（已截断）"));
    }
}
