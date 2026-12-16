// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 把挂载与技能索引追加到解释器自身生成的内置说明。

use crate::mounts::{methods, optional_start, qualified, result_type, type_name};
use lattice_cxp::{NodeName, OpDecl, act::ActMount};
use std::collections::BTreeSet;
use std::fmt::Write as _;

pub(super) fn render(mounts: &[ActMount]) -> String {
    let mut out = crate::globals::builtin_stub();
    for mount in mounts {
        let _ = write!(out, "\n\nclass {}:", mount.name.as_str());
        if mount.records.is_empty() && mount.handles.is_empty() {
            out.push_str("\n    ...");
        }
        let mut classes = Vec::new();
        for record in &mount.records {
            let mut class = format!("    class {}:", record.name);
            if let Some(docs) = &record.docs {
                class.push('\n');
                push_docstring(&mut class, docs, "        ");
            }
            if record.fields.is_empty() {
                class.push_str("\n        ...");
            }
            for f in &record.fields {
                if let Some(docs) = &f.docs {
                    for line in docs.lines() {
                        let _ = write!(class, "\n        # {line}");
                    }
                }
                let _ = write!(
                    class,
                    "\n        {}: {}",
                    f.name,
                    type_name(&mount.name, &f.ty)
                );
            }
            classes.push(class);
        }
        let mut seen = BTreeSet::new();
        let mut attrs = Vec::new();
        for h in &mount.handles {
            attrs.push(format!(
                "    {}: {}",
                h.name,
                qualified(&mount.name, &h.kind)
            ));
            if seen.insert(&h.kind) {
                let mut class = format!("    class {}:", h.kind);
                let mut methods = methods(mount, &h.kind).peekable();
                if methods.peek().is_none() {
                    class.push_str("\n        ...");
                }
                for op in methods {
                    push_method(&mut class, &mount.name, op);
                }
                classes.push(class);
            }
        }
        if !attrs.is_empty() {
            classes.push(attrs.join("\n"));
        }
        if !classes.is_empty() {
            out.push('\n');
            out.push_str(&classes.join("\n\n"));
        }
    }
    let mut skills = mounts
        .iter()
        .flat_map(|m| m.skills.iter().map(|s| (&m.name, s)))
        .peekable();
    if skills.peek().is_some() {
        out.push_str("\n\n# 技能索引");
    }
    for (mount, skill) in skills {
        let entry = format!(
            "{}（{}，{}）：{}",
            skill.name,
            qualified(mount, &skill.handle),
            skill.path,
            skill.description
        );
        for line in entry.lines() {
            let _ = write!(out, "\n# {line}");
        }
    }
    out
}

fn push_method(out: &mut String, mount: &NodeName, op: &OpDecl) {
    let _ = write!(out, "\n        def {}(self", op.method);
    let start = optional_start(op);
    for (i, param) in op.params.iter().enumerate() {
        let _ = write!(out, ", {}: {}", param.name, type_name(mount, &param.ty));
        if i >= start {
            out.push_str(" = None");
        }
    }
    let result = result_type(op).map_or_else(|| "None".to_owned(), |ty| type_name(mount, ty));
    let _ = write!(out, ") -> {result}:");
    if let Some(docs) = &op.docs {
        out.push('\n');
        push_docstring(out, docs, "            ");
    } else {
        out.push_str(" ...");
    }
}

fn push_docstring(out: &mut String, docs: &str, indent: &str) {
    let escaped = docs.replace('\\', "\\\\").replace('"', "\\\"");
    let lines: Vec<&str> = escaped.lines().collect();
    if lines.len() <= 1 {
        let _ = write!(
            out,
            "{indent}\"\"\"{}\"\"\"",
            lines.first().copied().unwrap_or("")
        );
    } else {
        let _ = write!(out, "{indent}\"\"\"");
        for line in lines {
            if line.is_empty() {
                out.push('\n');
            } else {
                let _ = write!(out, "\n{indent}{line}");
            }
        }
        let _ = write!(out, "\n{indent}\"\"\"");
    }
}

#[test]
fn qualified_types_and_skill_sources() {
    use serde_json::json;

    fn mount(name: &str, skill: &str) -> ActMount {
        serde_json::from_value(json!({
            "name":name,
            "records":[{"name":"Entry","docs":"目录项。","fields":[{"name":"name","ty":"String","docs":"名称"}]}],
            "handles":[{"name":"work","kind":"Dir","modes":["Read"],"effects":[],"attributes":{},"path":"/private"}],
            "ops":[
                {"handle_kind":"Dir","method":"list","docs":"列出目录项。\n传入 \".\" 表示根。","params":[
                    {"name":"path","ty":"String"},{"name":"all","ty":{"Option":"Bool"}}
                ],"returns":{"Result":{"ok":{"List":{"Record":"Entry"}}}},"effects":[]},
                {"handle_kind":"Dir","method":"check","params":[{"name":"item","ty":{"Record":"Entry"}}],"returns":"Unit","effects":[]}
            ],
            "skills":[{"name":skill,"handle":"work","path":format!("{skill}/SKILL.md"),"description":"第一行\n第二行"}]
        })).unwrap()
    }

    let text = render(&[mount("notes", "review"), mount("files", "edit")]);
    assert_eq!(
        text,
        r###"class TextView:
    def grep(self, pattern: str, before: int = 0, after: int = 0) -> TextView:
        pass
    def head(self, n: int) -> TextView:
        pass
    def splitlines(self, keepends: bool = False, /) -> list[str]:
        pass
    def tail(self, n: int) -> TextView:
        pass

def filter(func: None | typing.Callable, seq: typing.Iterable, /) -> list:
    pass

class json:
    def decode(x: str, /):
        pass
    def encode(x, /) -> str:
        pass

def map(func: typing.Callable, seq: typing.Iterable, /) -> list:
    pass

def print(*args) -> None:
    pass

class regex:
    def findall(pattern: str, s: str) -> list[str]:
        pass
    def match(pattern: str, s: str) -> bool:
        pass
    def replace(pattern: str, replacement: str, s: str) -> str:
        pass

class set:
    def __init__(self, arg: typing.Iterable = ..., /) -> None:
        pass
    def add(self, value, /) -> None:
        pass
    def clear(self) -> None:
        pass
    def difference(self, other: typing.Iterable, /) -> set[typing.Any]:
        pass
    def discard(self, value, /) -> None:
        pass
    def intersection(self, other: typing.Iterable, /) -> set[typing.Any]:
        pass
    def issubset(self, other: typing.Iterable, /) -> bool:
        pass
    def issuperset(self, other: typing.Iterable, /) -> bool:
        pass
    def pop(self):
        pass
    def remove(self, value, /) -> None:
        pass
    def symmetric_difference(self, other: typing.Iterable, /) -> set[typing.Any]:
        pass
    def union(self, other: typing.Iterable, /) -> set[typing.Any]:
        pass
    def update(self, other: typing.Iterable, /) -> None:
        pass

class struct:
    def __init__(self, *args, **kwargs) -> None:
        pass

def sum(xs: typing.Iterable[float | int]) -> float | int:
    pass

def text(s: str) -> TextView:
    pass

class notes:
    class Entry:
        """目录项。"""
        # 名称
        name: str

    class Dir:
        def list(self, path: str, all: bool | None = None) -> list[notes.Entry]:
            """
            列出目录项。
            传入 \".\" 表示根。
            """
        def check(self, item: notes.Entry) -> None: ...

    work: notes.Dir

class files:
    class Entry:
        """目录项。"""
        # 名称
        name: str

    class Dir:
        def list(self, path: str, all: bool | None = None) -> list[files.Entry]:
            """
            列出目录项。
            传入 \".\" 表示根。
            """
        def check(self, item: files.Entry) -> None: ...

    work: files.Dir

# 技能索引
# review（notes.work，review/SKILL.md）：第一行
# 第二行
# edit（files.work，edit/SKILL.md）：第一行
# 第二行"###
    );
}
