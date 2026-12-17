// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 每个挂载独立构造名义类型。绑定方法只持有声明，管道由单次求值独占。

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::sync::Arc;

use allocative::Allocative;
use lattice_cxp::{
    NodeName, OpDecl, RecordDecl, ReturnType, Ty,
    act::{ActCallReply, ActMount, ActRunOutput},
};
use serde_json::{Map, Number, Value as Json};
use starlark::any::ProvidesStaticType;
use starlark::environment::GlobalsBuilder;
use starlark::eval::{Arguments, Evaluator, ParametersSpec, ParametersSpecParam};
use starlark::typing::{
    ParamIsRequired, ParamSpec, Ty as StaticTy, TyStarlarkValue, TyUser, TyUserFields, TyUserParams,
};
use starlark::values::float::UnpackFloat;
use starlark::values::list::ListRef;
use starlark::values::structs::{AllocStruct, StructRef};
use starlark::values::type_repr::StarlarkTypeRepr;
use starlark::values::typing::TypeInstanceId;
use starlark::values::{
    FrozenValue, Heap, NoSerialize, StarlarkPagablePanic, StarlarkValue, UnpackValue, Value,
    starlark_value,
};

use crate::ScriptError;

pub(super) fn qualified(mount: &NodeName, name: &str) -> String {
    format!("{}.{name}", mount.as_str())
}

pub(super) fn type_name(mount: &NodeName, ty: &Ty) -> String {
    match ty {
        Ty::Bool => "bool".into(),
        Ty::String => "str".into(),
        Ty::Int => "int".into(),
        Ty::Float => "float".into(),
        Ty::Option(inner) => format!("{} | None", type_name(mount, inner)),
        Ty::List(inner) => format!("list[{}]", type_name(mount, inner)),
        Ty::Record(name) => qualified(mount, name),
    }
}

pub(super) fn methods<'a>(mount: &'a ActMount, kind: &'a str) -> impl Iterator<Item = &'a OpDecl> {
    mount.ops.iter().filter(move |op| op.handle_kind == kind)
}

pub(super) fn optional_start(op: &OpDecl) -> usize {
    op.params
        .iter()
        .rposition(|p| !matches!(p.ty, Ty::Option(_)))
        .map_or(0, |i| i + 1)
}

pub(super) fn result_type(op: &OpDecl) -> Option<&Ty> {
    match &op.returns {
        ReturnType::Unit => None,
        ReturnType::Direct(ty) => Some(ty),
        ReturnType::Result { ok } => ok.as_ref(),
    }
}

fn nominal(
    name: String,
    base: TyStarlarkValue,
    fields: impl Iterator<Item = (String, StaticTy)>,
) -> StaticTy {
    let user = TyUser::new(
        name,
        base,
        TypeInstanceId::r#gen(),
        TyUserParams {
            fields: TyUserFields {
                known: fields.collect(),
                unknown: false,
            },
            ..TyUserParams::default()
        },
    )
    .expect("构造脚本名义类型失败");
    StaticTy::custom(user)
}

type Records = BTreeMap<String, RecordDecl>;

struct Types<'a> {
    mount: &'a NodeName,
    records: &'a Arc<Records>,
    record_types: BTreeMap<String, StaticTy>,
}

impl Types<'_> {
    fn resolve(&mut self, ty: &Ty, param: bool) -> StaticTy {
        match ty {
            Ty::Bool => StaticTy::bool(),
            Ty::String => StaticTy::string(),
            Ty::Int => StaticTy::int(),
            Ty::Float if param => UnpackFloat::starlark_type_repr(),
            Ty::Float => StaticTy::float(),
            Ty::Option(inner) => StaticTy::union2(self.resolve(inner, param), StaticTy::none()),
            Ty::List(inner) => StaticTy::list(self.resolve(inner, param)),
            Ty::Record(name) if param => {
                StaticTy::union2(self.record(name), StructRef::starlark_type_repr())
            }
            Ty::Record(name) => self.record(name),
        }
    }

    fn record(&mut self, name: &str) -> StaticTy {
        if let Some(ty) = self.record_types.get(name) {
            return ty.clone();
        }
        // 递归引用先读到 struct，字段解析完毕后再换成完整类型。
        self.record_types
            .insert(name.to_owned(), StructRef::starlark_type_repr());
        let record = &self.records[name];
        let ty = nominal(
            qualified(self.mount, name),
            TyStarlarkValue::new::<RecordStub>(),
            record
                .fields
                .iter()
                .map(|f| (f.name.clone(), self.resolve(&f.ty, false))),
        );
        self.record_types.insert(name.to_owned(), ty.clone());
        ty
    }

    fn method(&mut self, op: &OpDecl) -> Method {
        let start = optional_start(op);
        let mut static_params = Vec::new();
        let mut runtime_params = Vec::new();
        for (i, p) in op.params.iter().enumerate() {
            let (required, slot) = if i >= start {
                (
                    ParamIsRequired::No,
                    ParametersSpecParam::Defaulted(FrozenValue::new_none()),
                )
            } else {
                (ParamIsRequired::Yes, ParametersSpecParam::Required)
            };
            static_params.push((p.name.as_str().into(), required, self.resolve(&p.ty, true)));
            runtime_params.push((p.name.as_str(), slot));
        }
        let params =
            ParamSpec::new_parts([], static_params, None, [], None).expect("构造方法签名失败");
        let result = result_type(op).map_or_else(StaticTy::none, |ty| self.resolve(ty, false));
        Method {
            mount: self.mount.clone(),
            op: op.clone(),
            records: self.records.clone(),
            ty: StaticTy::function(params, result),
            params: ParametersSpec::new_parts(&op.method, [], runtime_params, false, [], false),
        }
    }
}

// 只用于静态检查，运行时记录是可序列化的 struct。
#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
enum RecordStub {}

impl fmt::Display for RecordStub {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {}
    }
}

#[starlark_value(type = "lattice_record")]
impl<'v> StarlarkValue<'v> for RecordStub {}

pub(super) fn register(builder: &mut GlobalsBuilder, mounts: &[ActMount]) {
    for mount in mounts {
        let records = Arc::new(
            mount
                .records
                .iter()
                .map(|r| (r.name.clone(), r.clone()))
                .collect::<Records>(),
        );
        let mut types = Types {
            mount: &mount.name,
            records: &records,
            record_types: BTreeMap::new(),
        };
        let mut kinds = BTreeMap::new();
        let mut handles = BTreeMap::new();
        for handle in &mount.handles {
            let kind = kinds.entry(&handle.kind).or_insert_with(|| {
                let methods: BTreeMap<_, _> = methods(mount, &handle.kind)
                    .map(|op| (op.method.clone(), Arc::new(types.method(op))))
                    .collect();
                let ty = nominal(
                    qualified(&mount.name, &handle.kind),
                    TyStarlarkValue::new::<Handle>(),
                    methods.iter().map(|(name, m)| (name.clone(), m.ty.clone())),
                );
                Arc::new(Kind { ty, methods })
            });
            handles.insert(
                handle.name.clone(),
                Handle {
                    name: handle.name.clone(),
                    kind: kind.clone(),
                },
            );
        }
        let name = mount.name.as_str();
        let ty = nominal(
            name.into(),
            TyStarlarkValue::new::<Mount>(),
            handles
                .iter()
                .map(|(name, h)| (name.clone(), h.kind.ty.clone())),
        );
        builder.set(name, Mount { ty, handles });
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct Mount {
    ty: StaticTy,
    handles: BTreeMap<String, Handle>,
}

impl fmt::Display for Mount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{}>", self.ty)
    }
}

starlark::starlark_simple_value!(Mount);

#[starlark_value(type = "lattice_mount")]
impl<'v> StarlarkValue<'v> for Mount {
    fn typechecker_ty(&self) -> Option<StaticTy> {
        Some(self.ty.clone())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(self.handles.get(attribute)?.clone()))
    }
}

#[derive(Debug)]
struct Kind {
    ty: StaticTy,
    methods: BTreeMap<String, Arc<Method>>,
}

#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct Handle {
    name: String,
    #[allocative(skip)]
    kind: Arc<Kind>,
}

impl fmt::Display for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} {}>", self.kind.ty, self.name)
    }
}

starlark::starlark_simple_value!(Handle);

#[starlark_value(type = "lattice_handle")]
impl<'v> StarlarkValue<'v> for Handle {
    fn typechecker_ty(&self) -> Option<StaticTy> {
        Some(self.kind.ty.clone())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc(BoundMethod {
            handle: self.name.clone(),
            method: self.kind.methods.get(attribute)?.clone(),
        }))
    }
}

#[derive(Debug)]
struct Method {
    mount: NodeName,
    op: OpDecl,
    records: Arc<Records>,
    params: ParametersSpec<FrozenValue>,
    ty: StaticTy,
}

#[derive(Debug, ProvidesStaticType, NoSerialize, StarlarkPagablePanic, Allocative)]
struct BoundMethod {
    handle: String,
    #[allocative(skip)]
    method: Arc<Method>,
}

impl fmt::Display for BoundMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}",
            self.method.mount.as_str(),
            self.handle,
            self.method.op.method
        )
    }
}

starlark::starlark_simple_value!(BoundMethod);

#[derive(ProvidesStaticType)]
pub(super) struct Pipe<'a> {
    input: &'a mut dyn Read,
    output: &'a mut dyn Write,
    ordinal: usize,
}

impl<'a> Pipe<'a> {
    pub(super) fn new(input: &'a mut dyn Read, output: &'a mut dyn Write) -> Self {
        Self {
            input,
            output,
            ordinal: 0,
        }
    }
}

#[starlark_value(type = "lattice_method")]
impl<'v> StarlarkValue<'v> for BoundMethod {
    fn typechecker_ty(&self) -> Option<StaticTy> {
        Some(self.method.ty.clone())
    }

    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let m = &self.method;
        let mut slots = vec![None; m.params.len()];
        m.params.collect(args, &mut slots, eval.heap())?;
        let mut arguments = Map::new();
        for (p, slot) in m.op.params.iter().zip(slots) {
            let value = slot.expect("形参槽位应已填充");
            arguments.insert(
                p.name.clone(),
                m.encode(value, &p.ty, &p.name)
                    .map_err(starlark::Error::new_other)?,
            );
        }
        let pipe = eval
            .extra_mut
            .as_deref_mut()
            .and_then(|extra| extra.downcast_mut::<Pipe>())
            .expect("求值器应已绑定管道");
        crate::send(
            pipe.output,
            &ActRunOutput::Call {
                mount: m.mount.clone(),
                handle: self.handle.clone(),
                method: m.op.method.clone(),
                arguments: Json::Object(arguments),
            },
        )
        .unwrap_or_else(|e| crate::fatal(e));
        let ordinal = pipe.ordinal;
        pipe.ordinal += 1;
        let failure = |reason: String| {
            starlark::Error::new_other(ScriptError(format!(
                "子调用 #{ordinal} `{self}` 失败{reason}"
            )))
        };
        match crate::read(pipe.input) {
            ActCallReply::Error { error } => {
                Err(failure(format!("（{}）：{}", error.code, error.message)))
            }
            ActCallReply::Result { value } => match result_type(&m.op) {
                None => Ok(Value::new_none()),
                Some(ty) => m
                    .decode(&value, ty, "返回值", eval.heap())
                    .map_err(|e| failure(format!("：{e}"))),
            },
        }
    }
}

impl Method {
    fn encode(&self, val: Value<'_>, ty: &Ty, path: &str) -> Result<Json, ScriptError> {
        let mismatch = || {
            ScriptError(format!(
                "参数 `{path}` 应为 {}，实际为 {}",
                type_name(&self.mount, ty),
                val.get_type()
            ))
        };
        match ty {
            Ty::Bool => val.unpack_bool().map(Json::Bool).ok_or_else(mismatch),
            Ty::String => val.unpack_str().map(Json::from).ok_or_else(mismatch),
            Ty::Int => {
                if val.get_type() != "int" {
                    return Err(mismatch());
                }
                let number = val
                    .to_json_value()
                    .map_err(|e| ScriptError(e.to_string()))?;
                if !number.is_i64() && !number.is_u64() {
                    return Err(ScriptError(format!("参数 `{path}` 超出 64 位整数范围")));
                }
                Ok(number)
            }
            Ty::Float => {
                let Some(UnpackFloat(f)) =
                    UnpackFloat::unpack_value(val).map_err(|_| mismatch())?
                else {
                    return Err(mismatch());
                };
                Number::from_f64(f)
                    .map(Json::Number)
                    .ok_or_else(|| ScriptError(format!("参数 `{path}` 不能为 NaN 或无穷大")))
            }
            Ty::Option(_) if val.is_none() => Ok(Json::Null),
            Ty::Option(inner) => self.encode(val, inner, path),
            Ty::List(inner) => {
                let list = ListRef::from_value(val).ok_or_else(mismatch)?;
                let mut out = Vec::with_capacity(list.len());
                for (i, item) in list.iter().enumerate() {
                    out.push(self.encode(item, inner, &format!("{path}[{i}]"))?);
                }
                Ok(Json::Array(out))
            }
            Ty::Record(name) => {
                let record = StructRef::from_value(val).ok_or_else(mismatch)?;
                let mut fields: BTreeMap<_, _> =
                    record.iter().map(|(k, v)| (k.as_str(), v)).collect();
                let mut out = Map::new();
                for f in &self.records[name].fields {
                    let key = &f.name;
                    let value = match fields.remove(key.as_str()) {
                        Some(v) => self.encode(v, &f.ty, &format!("{path}.{key}"))?,
                        None if matches!(f.ty, Ty::Option(_)) => Json::Null,
                        None => return Err(ScriptError(format!("参数 `{path}` 缺少字段 `{key}`"))),
                    };
                    out.insert(key.clone(), value);
                }
                if let Some(key) = fields.keys().next() {
                    return Err(ScriptError(format!("参数 `{path}` 含多余字段 `{key}`")));
                }
                Ok(Json::Object(out))
            }
        }
    }

    fn decode<'v>(
        &self,
        val: &Json,
        ty: &Ty,
        path: &str,
        heap: Heap<'v>,
    ) -> Result<Value<'v>, ScriptError> {
        let mismatch = || ScriptError(format!("`{path}` 应为 {}", type_name(&self.mount, ty)));
        match ty {
            Ty::Bool => val.as_bool().map(Value::new_bool).ok_or_else(mismatch),
            Ty::String => val.as_str().map(|s| heap.alloc(s)).ok_or_else(mismatch),
            Ty::Int => val
                .as_i64()
                .map(|n| heap.alloc(n))
                .or_else(|| val.as_u64().map(|n| heap.alloc(n)))
                .ok_or_else(mismatch),
            Ty::Float => val.as_f64().map(|f| heap.alloc(f)).ok_or_else(mismatch),
            Ty::Option(_) if val.is_null() => Ok(Value::new_none()),
            Ty::Option(inner) => self.decode(val, inner, path, heap),
            Ty::List(inner) => {
                let list = val.as_array().ok_or_else(mismatch)?;
                let mut out = Vec::with_capacity(list.len());
                for (i, item) in list.iter().enumerate() {
                    out.push(self.decode(item, inner, &format!("{path}[{i}]"), heap)?);
                }
                Ok(heap.alloc(out))
            }
            Ty::Record(name) => {
                let obj = val.as_object().ok_or_else(mismatch)?;
                let mut fields = Vec::new();
                for f in &self.records[name].fields {
                    let key = &f.name;
                    let raw = obj
                        .get(key)
                        .ok_or_else(|| ScriptError(format!("`{path}` 缺少字段 `{key}`")))?;
                    fields.push((
                        key.as_str(),
                        self.decode(raw, &f.ty, &format!("{path}.{key}"), heap)?,
                    ));
                }
                Ok(heap.alloc(AllocStruct(fields)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_cxp::{
        ToolError,
        act::{ActContent, read_message, write_message},
    };
    use serde_json::json;

    fn mount() -> ActMount {
        serde_json::from_value(json!({
            "name":"files","skills":[],
            "handles":[
                {"name":"ro","kind":"ReadDir","modes":["Read"],"effects":[],"attributes":{}},
                {"name":"work","kind":"WriteDir","modes":["ReadWrite"],"effects":["Write"],"attributes":{}}
            ],
            "records":[
                {"name":"Entry","fields":[{"name":"name","ty":"String"},{"name":"size","ty":{"Option":"Int"}}]},
                {"name":"Other","fields":[{"name":"parent","ty":{"Option":{"Record":"Other"}}}]}
            ],
            "ops":[
                {"handle_kind":"ReadDir","method":"read","params":[{"name":"path","ty":"String"},{"name":"missing_ok","ty":{"Option":"Bool"}}],"returns":{"Direct":{"Record":"Entry"}},"effects":[]},
                {"handle_kind":"ReadDir","method":"other","params":[],"returns":{"Direct":{"Record":"Other"}},"effects":[]},
                {"handle_kind":"WriteDir","method":"write","params":[{"name":"entry","ty":{"Record":"Entry"}}],"returns":"Unit","effects":["Write"]}
            ]
        })).unwrap()
    }

    fn execute(
        script: &str,
        replies: &[ActCallReply],
    ) -> (Result<ActContent, ToolError>, Vec<ActRunOutput>) {
        let mut input = Vec::new();
        for reply in replies {
            write_message(&mut input, reply).unwrap();
        }
        let mut output = Vec::new();
        let result = crate::script::run(script, &[mount()], &mut input.as_slice(), &mut output);
        let mut bytes = output.as_slice();
        let mut calls = Vec::new();
        while let Some(call) = read_message(&mut bytes).unwrap() {
            calls.push(call);
        }
        (result, calls)
    }

    fn entry() -> ActCallReply {
        ActCallReply::Result {
            value: json!({"name":"示例","size":null}),
        }
    }

    #[test]
    fn rejects_bad_calls_before_dispatch() {
        for line in [
            "files.ro.write(struct(name='a'))",
            "files.nope.read('b')",
            "files.ro.read(wrong='c')",
            "files.ro.read()",
            "files.ro.read(5)",
            "files.work.write(files.ro.other())",
            "return files.ro.other().parnet",
            "return files.ro.read('d').naem",
        ] {
            let (result, calls) = execute(&format!("files.ro.read('探针')\n{line}"), &[entry()]);
            assert!(calls.is_empty(), "{line} 发出了调用");
            let err = result.unwrap_err();
            assert_eq!(err.code, "script_error");
            assert!(
                err.message.starts_with("静态检查失败（第 2 行）"),
                "{}",
                err.message
            );
        }
    }

    #[test]
    fn dispatches_arguments_and_decodes_records() {
        let (result, calls) = execute(
            "item = files.ro.read('a')\nfiles.work.write(entry=struct(name=item.name))\nreturn item.name",
            &[entry(), ActCallReply::Result { value: Json::Null }],
        );
        assert_eq!(result.unwrap().value, json!("示例"));
        let mount = NodeName::parse("files").unwrap();
        assert_eq!(
            calls,
            [
                ActRunOutput::Call {
                    mount: mount.clone(),
                    handle: "ro".into(),
                    method: "read".into(),
                    arguments: json!({"path":"a","missing_ok":null})
                },
                ActRunOutput::Call {
                    mount,
                    handle: "work".into(),
                    method: "write".into(),
                    arguments: json!({"entry":{"name":"示例","size":null}})
                }
            ]
        );
    }

    #[test]
    fn aborts_on_reply_error() {
        let (result, calls) = execute(
            "files.ro.read('a')\nfiles.ro.read('b')\nfail('哨兵')",
            &[
                entry(),
                ActCallReply::Error {
                    error: ToolError::new("Missing", "路径不存在"),
                },
            ],
        );
        assert_eq!(calls.len(), 2);
        let err = result.unwrap_err();
        assert_eq!(err.code, "script_error");
        assert!(
            err.message.starts_with("求值失败（第 2 行）"),
            "{}",
            err.message
        );
        assert!(
            err.message
                .contains("子调用 #1 `files.ro.read` 失败（Missing）：路径不存在"),
            "{}",
            err.message
        );
    }

    #[test]
    fn rejects_extra_fields_at_runtime() {
        let (result, calls) = execute(
            "def save(x):\n    files.work.write(x)\nsave(struct(name='a', extra=True))",
            &[],
        );
        assert!(calls.is_empty());
        let err = result.unwrap_err();
        assert_eq!(err.code, "script_error");
        assert!(
            err.message.starts_with("求值失败（第 2 行）")
                && err.message.contains("多余字段 `extra`"),
            "{}",
            err.message
        );
    }
}
