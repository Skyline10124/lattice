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
        let mut sep = "\n";
        for record in &mount.records {
            let _ = write!(out, "{sep}    class {}:", record.name);
            sep = "\n\n";
            if let Some(docs) = &record.docs {
                push_docstring(&mut out, docs, "        ");
            }
            if record.fields.is_empty() {
                out.push_str("\n        ...");
            }
            for f in &record.fields {
                if let Some(docs) = &f.docs {
                    for line in docs.lines() {
                        let _ = write!(out, "\n        # {line}");
                    }
                }
                let _ = write!(
                    out,
                    "\n        {}: {}",
                    f.name,
                    type_name(&mount.name, &f.ty)
                );
            }
        }
        let mut seen = BTreeSet::new();
        for h in &mount.handles {
            if !seen.insert(&h.kind) {
                continue;
            }
            let _ = write!(out, "{sep}    class {}:", h.kind);
            sep = "\n\n";
            let mut methods = methods(mount, &h.kind).peekable();
            if methods.peek().is_none() {
                out.push_str("\n        ...");
            }
            for op in methods {
                push_method(&mut out, &mount.name, op);
            }
        }
        if !mount.handles.is_empty() {
            out.push('\n');
            for h in &mount.handles {
                let _ = write!(out, "\n    {}: {}", h.name, qualified(&mount.name, &h.kind));
            }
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
        push_docstring(out, docs, "            ");
    } else {
        out.push_str(" ...");
    }
}

fn push_docstring(out: &mut String, docs: &str, indent: &str) {
    let escaped = docs.replace('\\', "\\\\").replace('"', "\\\"");
    let mut lines = escaped.lines();
    let _ = write!(out, "\n{indent}\"\"\"");
    if lines.clone().nth(1).is_none() {
        out.push_str(lines.next().unwrap_or_default());
    } else {
        for line in lines {
            out.push('\n');
            if !line.is_empty() {
                out.push_str(indent);
                out.push_str(line);
            }
        }
        out.push('\n');
        out.push_str(indent);
    }
    out.push_str("\"\"\"");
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
    let (builtins, mounts) = text.split_once("\n\nclass notes:").unwrap();
    for declaration in [
        "class TextView:",
        "def filter(",
        "class json:",
        "def map(",
        "def print(",
        "class regex:",
        "class set:",
        "class struct:",
        "def sum(",
        "def text(",
    ] {
        assert!(
            builtins.lines().any(|line| line.starts_with(declaration)),
            "缺少内置声明 {declaration}"
        );
    }
    assert!(!text.contains("/private"), "说明泄露了句柄路径");

    let (notes, rest) = mounts.split_once("\n\nclass files:").unwrap();
    let (files, skills) = rest.split_once("\n\n# 技能索引\n").unwrap();
    for (name, body) in [("notes", notes), ("files", files)] {
        assert!(body.contains(
            "class Entry:\n        \"\"\"目录项。\"\"\"\n        # 名称\n        name: str"
        ));
        assert!(body.contains(&format!(
            "def list(self, path: str, all: bool | None = None) -> list[{name}.Entry]:"
        )));
        assert!(body.contains(r#"传入 \".\" 表示根。"#));
        assert!(body.contains(&format!("def check(self, item: {name}.Entry) -> None: ...")));
        assert!(body.ends_with(&format!("work: {name}.Dir")));
    }
    assert_eq!(
        skills,
        "# review（notes.work，review/SKILL.md）：第一行\n# 第二行\n# edit（files.work，edit/SKILL.md）：第一行\n# 第二行"
    );
}
