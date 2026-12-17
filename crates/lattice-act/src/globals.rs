// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! `act` 解释器全局环境构建与扩展函数。

use starlark::docs::{DocFunction, DocItem, DocMember, DocParam, DocType};
use starlark::environment::{Globals, GlobalsBuilder, LibraryExtension};
use starlark::starlark_module;
use starlark::typing::Ty;
use starlark::values::Heap;
use starlark::values::ValueOfUnchecked;
use starlark::values::float::UnpackFloat;
use starlark::values::typing::StarlarkIter;

use crate::text::TextView;
use lattice_cxp::act::ActMount;

/// 移除反思与元编程全局函数后构造 `act` 使用的全局环境，并按上下文注入句柄与绑定方法。
pub(super) fn build_globals(mounts: &[ActMount]) -> Globals {
    let standard = Globals::standard();

    let mut builder = GlobalsBuilder::new();
    builder.frozen_heap().add_reference(standard.heap());
    for (name, value) in standard.iter() {
        if !matches!(name, "dir" | "getattr" | "hasattr" | "type") {
            builder.set(name, value);
        }
    }
    register_act_globals(&mut builder);
    crate::mounts::register(&mut builder, mounts);
    builder.build()
}

/// 从 `act` 扩展、新增全局与 `TextView` 的文档生成紧凑、按名称排序的 `.pyi` 类型存根（不含标准内置）。
pub(super) fn builtin_stub() -> String {
    let mut builder = GlobalsBuilder::new();
    register_act_globals(&mut builder);
    let mut docs = builder.build().documentation();
    docs.members.insert(
        "TextView".into(),
        DocItem::Type(DocType::from_starlark_value::<TextView>()),
    );
    docs.members.sort_keys();
    docs.members
        .into_iter()
        .filter_map(|(name, item)| render_doc_item(&name, item))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn register_act_globals(builder: &mut GlobalsBuilder) {
    for ext in [
        LibraryExtension::Json,
        LibraryExtension::SetType,
        LibraryExtension::StructType,
        LibraryExtension::Map,
        LibraryExtension::Filter,
        LibraryExtension::Print,
    ] {
        ext.add(builder);
    }
    register_core_helpers(builder);
    register_regex(builder);
}

fn render_doc_item(name: &str, item: DocItem) -> Option<String> {
    let mut out = String::new();
    let mut push = |member: String| {
        for line in member.lines() {
            out.push_str("\n    ");
            out.push_str(line);
        }
    };
    match item {
        DocItem::Member(member) => return Some(render_doc_member(name, member, false)),
        DocItem::Module(mut module) => {
            module.members.sort_keys();
            for (name, item) in module.members {
                if let Some(rendered) = render_doc_item(&name, item) {
                    push(rendered);
                }
            }
        }
        DocItem::Type(mut ty) => {
            if let Some(mut ctor) = ty.constructor {
                ctor.ret.typ = Ty::none();
                push(render_doc_function("__init__", ctor, true));
            }
            ty.members.sort_keys();
            for (name, member) in ty.members {
                push(render_doc_member(&name, member, true));
            }
        }
    }
    (!out.is_empty()).then(|| format!("class {name}:{out}"))
}

fn render_doc_member(name: &str, member: DocMember, with_self: bool) -> String {
    match member {
        DocMember::Function(func) => render_doc_function(name, func, with_self),
        DocMember::Property(prop) => format!("{name}: {}", prop.typ),
    }
}

fn render_doc_function(name: &str, mut func: DocFunction, with_self: bool) -> String {
    func.docs = None;
    func.ret.docs = None;
    if with_self {
        let params = &mut func.params;
        let first = if params.pos_only.is_empty() {
            &mut params.pos_or_named
        } else {
            &mut params.pos_only
        };
        first.insert(
            0,
            DocParam {
                name: "self".to_owned(),
                docs: None,
                typ: Ty::any(),
                default_value: None,
            },
        );
    }
    func.render_as_code(name).replace("struct(..)", "struct")
}

#[starlark_module]
fn register_core_helpers(builder: &mut GlobalsBuilder) {
    fn sum<'v>(
        xs: ValueOfUnchecked<'v, StarlarkIter<UnpackFloat>>,
        heap: Heap<'v>,
    ) -> starlark::Result<ValueOfUnchecked<'v, UnpackFloat>> {
        let mut acc = heap.alloc(0i32);
        for item in xs.get().iterate(heap)? {
            acc = acc.add(item, heap)?;
        }
        Ok(ValueOfUnchecked::new(acc))
    }

    fn text(s: &str) -> starlark::Result<TextView> {
        Ok(TextView::new(s))
    }
}

fn register_regex(builder: &mut GlobalsBuilder) {
    #[starlark_module]
    fn regex_members(builder: &mut GlobalsBuilder) {
        fn r#match(pattern: &str, s: &str) -> starlark::Result<bool> {
            let re = crate::regex(pattern)?;
            Ok(re.find(s).is_some_and(|m| m.start() == 0))
        }

        fn findall(pattern: &str, s: &str) -> starlark::Result<Vec<String>> {
            let re = crate::regex(pattern)?;
            Ok(re.find_iter(s).map(|m| m.as_str().to_owned()).collect())
        }

        fn replace(pattern: &str, replacement: &str, s: &str) -> starlark::Result<String> {
            let re = crate::regex(pattern)?;
            Ok(re.replace_all(s, replacement).into_owned())
        }
    }

    builder.namespace("regex", regex_members);
}
