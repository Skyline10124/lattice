// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 目录、写入调用及回执共用固定的节点身份、调用身份和目录摘要。

use super::CaseBook;
use crate::{
    CXP_VERSION, CallId, Capabilities, Catalog, CatalogDigest, Change, DescribeOk, EffectEntry,
    EffectKind, EnvironmentSummary, ExecuteOutcome, FieldDecl, Frame, Handle, Mode, OpDecl,
    OutcomeKind, ParamDecl, Receipt, ReceiptLookup, ReceiptOutcome, ReceiptSummary, RecordDecl,
    RejectCode, Request, Residue, Response, ReturnType, Seam, SeamDirection, SeamPolicy,
    SkillEntry, ToolError, Ty,
};
use serde_json::json;

const NODE_ID: &str = "9a200d82-17be-4519-a35c-57cf2944fa6c";

fn digest() -> CatalogDigest {
    CatalogDigest::parse("86c3ba42cc37fdd1df2e9dd4cd93d5deff08cf4e455435770d3d12e1c4ff72f2")
        .unwrap()
}

fn call_id() -> CallId {
    CallId {
        invocation_id: "fa5f1746-86c3-4a52-95ac-ad9402159b76".into(),
        ordinal: 1,
    }
}

fn directory() -> Handle {
    Handle {
        name: "work".into(),
        kind: "WriteDir".into(),
        effects: vec![EffectKind::Write],
        modes: vec![Mode::Read, Mode::ReadWrite],
        attributes: [("encoding".into(), json!("utf-8"))].into(),
        path: Some("/home/lin/project".into()),
    }
}

fn process() -> Handle {
    Handle {
        name: "shell".into(),
        kind: "ExecEnv".into(),
        effects: vec![EffectKind::Exec],
        modes: vec![],
        attributes: Default::default(),
        path: None,
    }
}

fn seam() -> Seam {
    Seam {
        from: "work".into(),
        to: "shell".into(),
        direction: SeamDirection::Integrity,
        policy: SeamPolicy::Deny,
    }
}

fn record() -> RecordDecl {
    RecordDecl {
        name: "Entry".into(),
        docs: Some("写入后的文件信息".into()),
        fields: vec![FieldDecl {
            name: "size".into(),
            ty: Ty::Int,
            docs: Some("字节数".into()),
        }],
    }
}

fn returns_entry() -> ReturnType {
    ReturnType::Result {
        ok: Some(Ty::Record("Entry".into())),
    }
}

fn write_op() -> OpDecl {
    OpDecl {
        handle_kind: "WriteDir".into(),
        method: "write".into(),
        docs: Some("写入文本并返回文件信息".into()),
        params: vec![
            ParamDecl {
                name: "path".into(),
                ty: Ty::String,
            },
            ParamDecl {
                name: "text".into(),
                ty: Ty::String,
            },
        ],
        returns: returns_entry(),
        effects: vec![EffectKind::Write],
    }
}

pub(crate) fn skill() -> SkillEntry {
    SkillEntry {
        name: "review".into(),
        description: "审查代码".into(),
        handle: "work".into(),
        path: "review/SKILL.md".into(),
    }
}

pub(crate) fn catalog() -> Catalog {
    Catalog::new(
        digest(),
        EnvironmentSummary::new(vec![directory(), process()], vec![seam()]).unwrap(),
        vec!["/home/lin/.state".into()],
        vec![write_op()],
        vec![record()],
    )
    .unwrap()
}

pub(crate) fn description() -> DescribeOk {
    DescribeOk::new(catalog(), vec![skill()])
}

fn change() -> Change {
    Change {
        target: "note.txt".into(),
        action: "write".into(),
        diff: Some("+ok\n".into()),
        diff_truncated: false,
        residue: Residue::NotRetained,
    }
}

pub(crate) fn receipt() -> Receipt {
    Receipt {
        call_id: call_id(),
        handle: "work".into(),
        method: "write".into(),
        catalog_digest: digest(),
        outcome: ReceiptOutcome::Succeeded {
            content: json!({"size":3}),
        },
        effects: vec![EffectEntry::new("work", EffectKind::Write, vec![change()]).unwrap()],
        truncated: false,
    }
}

fn summary() -> ReceiptSummary {
    ReceiptSummary::from_receipt(&receipt())
}

fn error() -> ToolError {
    ToolError::new("SeamBlocked", "禁止执行工作目录中的文件")
}

fn succeeded() -> ExecuteOutcome {
    ExecuteOutcome::Succeeded {
        content: json!({"size":3}),
        receipt_summary: summary(),
    }
}

fn structs(book: &mut CaseBook) {
    let full = description();
    let empty = Catalog::new(
        CatalogDigest::parse("503b7d125949e82b4ded58a8a60bfc3714a4076b4f43845a26af2cea3d6ad50f")
            .unwrap(),
        EnvironmentSummary::new(vec![], vec![]).unwrap(),
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let minimal = DescribeOk::new(empty, vec![]);
    book.insert_struct_pair("describe_ok", &full, &minimal);
    book.insert_struct_pair(
        "environment_summary",
        full.catalog().environment_summary(),
        minimal.catalog().environment_summary(),
    );
    book.insert_struct_pair(
        "catalog_digest",
        full.catalog().digest(),
        minimal.catalog().digest(),
    );
    book.insert_struct_pair("handle", &directory(), &process());
    book.insert_struct_pair(
        "seam",
        &seam(),
        &Seam {
            policy: SeamPolicy::Allow,
            ..seam()
        },
    );
    book.insert_struct_pair(
        "op_decl",
        &write_op(),
        &OpDecl {
            handle_kind: "WriteDir".into(),
            method: "exists".into(),
            docs: None,
            params: vec![],
            returns: ReturnType::Direct(Ty::Bool),
            effects: vec![],
        },
    );
    book.insert_struct_pair(
        "param_decl",
        &ParamDecl {
            name: "limit".into(),
            ty: Ty::Option(Box::new(Ty::Int)),
        },
        &write_op().params[0],
    );
    let field = FieldDecl {
        name: "size".into(),
        ty: Ty::Int,
        docs: None,
    };
    book.insert_struct_pair("field_decl", &record().fields[0], &field);
    book.insert_struct_pair(
        "record_decl",
        &record(),
        &RecordDecl {
            docs: None,
            fields: vec![field],
            ..record()
        },
    );
    book.insert_struct_pair(
        "skill_entry",
        &skill(),
        &SkillEntry {
            path: "SKILL.md".into(),
            ..skill()
        },
    );
    book.insert_struct_pair(
        "call_id",
        &call_id(),
        &CallId {
            ordinal: 0,
            ..call_id()
        },
    );
    book.insert_struct_pair("protocol_version", &CXP_VERSION, &CXP_VERSION);
    book.insert_struct_pair(
        "capabilities",
        &capabilities(),
        &Capabilities {
            settle_grace_ms: 100,
            receipt_retention_ms: 0,
        },
    );
    book.insert_struct_pair(
        "tool_error",
        &error(),
        &ToolError::new("Missing", "文件不存在"),
    );
    let cancelled = Receipt {
        effects: vec![],
        outcome: ReceiptOutcome::Cancelled,
        ..receipt()
    };
    book.insert_struct_pair("receipt", &receipt(), &cancelled);
    book.insert_struct_pair(
        "receipt_summary",
        &summary(),
        &ReceiptSummary::from_receipt(&cancelled),
    );
    let no_diff = Change {
        diff: None,
        ..change()
    };
    book.insert_struct_pair("change", &change(), &no_diff);
    book.insert_struct_pair(
        "effect_entry",
        &receipt().effects[0],
        &EffectEntry::new("work", EffectKind::Write, vec![no_diff]).unwrap(),
    );
    book.insert_struct_pair(
        "request_frame",
        &Frame {
            request_id: 3,
            message: execute(),
        },
        &Frame {
            request_id: 2,
            message: Request::Describe,
        },
    );
    book.insert_struct_pair(
        "response_frame",
        &Frame {
            request_id: 3,
            message: Response::ExecuteResult {
                outcome: succeeded(),
            },
        },
        &Frame {
            request_id: 4,
            message: Response::CancelOk,
        },
    );
}

fn declarations(book: &mut CaseBook) {
    enum_fragments!(
        book,
        "ty",
        Ty {
            ("bool", Ty::Bool => Ty::Bool),
            ("string", Ty::String => Ty::String),
            ("int", Ty::Int => Ty::Int),
            ("float", Ty::Float => Ty::Float),
            ("option", Ty::Option(_) => Ty::Option(Box::new(Ty::Bool))),
            ("list", Ty::List(_) => Ty::List(Box::new(Ty::String))),
            ("record", Ty::Record(_) => Ty::Record("Entry".into())),
        }
    );
    enum_fragments!(
        book,
        "return_type",
        ReturnType {
            ("unit", ReturnType::Unit => ReturnType::Unit),
            ("direct", ReturnType::Direct(_) => ReturnType::Direct(Ty::String)),
            ("result", ReturnType::Result { ok: Some(_) } => returns_entry()),
            ("result_unit", ReturnType::Result { ok: None } => ReturnType::Result { ok: None }),
        }
    );
    enum_fragments!(
        book,
        "effect_kind",
        EffectKind {
            ("write", EffectKind::Write => EffectKind::Write),
            ("exec", EffectKind::Exec => EffectKind::Exec),
            ("emit", EffectKind::Emit => EffectKind::Emit),
        }
    );
    enum_fragments!(
        book,
        "mode",
        Mode {
            ("read", Mode::Read => Mode::Read),
            ("read_write", Mode::ReadWrite => Mode::ReadWrite),
        }
    );
    enum_fragments!(
        book,
        "seam_direction",
        SeamDirection {
            ("integrity", SeamDirection::Integrity => SeamDirection::Integrity),
            ("confidentiality", SeamDirection::Confidentiality => SeamDirection::Confidentiality),
        }
    );
    enum_fragments!(
        book,
        "seam_policy",
        SeamPolicy {
            ("allow", SeamPolicy::Allow => SeamPolicy::Allow),
            ("deny", SeamPolicy::Deny => SeamPolicy::Deny),
        }
    );
    enum_fragments!(
        book,
        "residue",
        Residue {
            ("none", Residue::None => Residue::None),
            ("not_retained", Residue::NotRetained => Residue::NotRetained),
            ("regenerable", Residue::Regenerable => Residue::Regenerable),
            ("internal_state", Residue::InternalState => Residue::InternalState),
            ("external", Residue::External => Residue::External),
        }
    );
    enum_fragments!(
        book,
        "reject_code",
        RejectCode {
            (
                "duplicate_invocation",
                RejectCode::DuplicateInvocation => RejectCode::DuplicateInvocation
            ),
            ("catalog_mismatch", RejectCode::CatalogMismatch => RejectCode::CatalogMismatch),
            ("invalid_request", RejectCode::InvalidRequest => RejectCode::InvalidRequest),
        }
    );
    enum_fragments!(
        book,
        "outcome_kind",
        OutcomeKind {
            ("succeeded", OutcomeKind::Succeeded => OutcomeKind::Succeeded),
            ("failed", OutcomeKind::Failed => OutcomeKind::Failed),
            ("cancelled", OutcomeKind::Cancelled => OutcomeKind::Cancelled),
            ("deadline", OutcomeKind::Deadline => OutcomeKind::Deadline),
            ("indeterminate", OutcomeKind::Indeterminate => OutcomeKind::Indeterminate),
        }
    );
}

fn outcomes(book: &mut CaseBook) {
    enum_fragments!(
        book,
        "receipt_outcome",
        ReceiptOutcome {
            ("succeeded", ReceiptOutcome::Succeeded { .. } => receipt().outcome),
            ("failed", ReceiptOutcome::Failed { .. } => ReceiptOutcome::Failed { error: error() }),
            ("cancelled", ReceiptOutcome::Cancelled => ReceiptOutcome::Cancelled),
            ("deadline", ReceiptOutcome::Deadline => ReceiptOutcome::Deadline),
            (
                "indeterminate",
                ReceiptOutcome::Indeterminate { .. } => ReceiptOutcome::Indeterminate {
                    reason: "未收到写入确认".into(),
                }
            ),
        }
    );
    enum_fragments!(
        book,
        "receipt_lookup",
        ReceiptLookup {
            ("never_executed", ReceiptLookup::NeverExecuted => ReceiptLookup::NeverExecuted),
            ("pending", ReceiptLookup::Pending => ReceiptLookup::Pending),
            ("settled", ReceiptLookup::Settled { .. } => ReceiptLookup::Settled { receipt: receipt() }),
            (
                "expired",
                ReceiptLookup::Expired { .. } => ReceiptLookup::Expired {
                    outcome: OutcomeKind::Failed,
                }
            ),
        }
    );
    enum_fragments!(
        book,
        "execute_outcome",
        ExecuteOutcome {
            ("succeeded", ExecuteOutcome::Succeeded { .. } => succeeded()),
            (
                "failed",
                ExecuteOutcome::Failed { receipt_summary: Some(_), .. } => ExecuteOutcome::Failed {
                    error: ToolError::new("WriteFailed", "文件写入不完整"),
                    receipt_summary: Some(summary()),
                }
            ),
            (
                "failed_minimal",
                ExecuteOutcome::Failed { receipt_summary: None, .. } => ExecuteOutcome::Failed {
                    error: error(),
                    receipt_summary: None,
                }
            ),
            (
                "cancelled",
                ExecuteOutcome::Cancelled { receipt_summary: Some(_) } => ExecuteOutcome::Cancelled {
                    receipt_summary: Some(summary()),
                }
            ),
            (
                "cancelled_minimal",
                ExecuteOutcome::Cancelled { receipt_summary: None } => ExecuteOutcome::Cancelled {
                    receipt_summary: None,
                }
            ),
            (
                "deadline",
                ExecuteOutcome::Deadline { receipt_summary: Some(_) } => ExecuteOutcome::Deadline {
                    receipt_summary: Some(summary()),
                }
            ),
            (
                "deadline_minimal",
                ExecuteOutcome::Deadline { receipt_summary: None } => ExecuteOutcome::Deadline {
                    receipt_summary: None,
                }
            ),
            (
                "indeterminate",
                ExecuteOutcome::Indeterminate { receipt_summary: Some(_), .. } => ExecuteOutcome::Indeterminate {
                    reason: "未收到确认".into(),
                    receipt_summary: Some(summary()),
                }
            ),
            (
                "indeterminate_minimal",
                ExecuteOutcome::Indeterminate { receipt_summary: None, .. } => ExecuteOutcome::Indeterminate {
                    reason: "未收到确认".into(),
                    receipt_summary: None,
                }
            ),
        }
    );
}

fn capabilities() -> Capabilities {
    Capabilities {
        settle_grace_ms: 5000,
        receipt_retention_ms: 86_400_000,
    }
}

fn execute() -> Request {
    Request::Execute {
        call_id: call_id(),
        catalog_digest: digest(),
        handle: "work".into(),
        method: "write".into(),
        arguments: json!({"path":"note.txt","text":"ok\n"}),
        remaining_ms: 30000,
        output_limit: 65536,
    }
}

fn messages(book: &mut CaseBook) {
    let hello = Request::Hello {
        supported_versions: vec![CXP_VERSION],
    };
    let cancel = Request::Cancel { call_id: call_id() };
    let query = Request::Receipt { call_id: call_id() };
    enum_fragments!(
        book,
        "request",
        Request {
            ("hello", Request::Hello { .. } => hello.clone()),
            ("describe", Request::Describe => Request::Describe),
            ("execute", Request::Execute { .. } => execute()),
            ("cancel", Request::Cancel { .. } => cancel.clone()),
            ("receipt", Request::Receipt { .. } => query.clone()),
        }
    );
    let accepted = Response::HelloOk {
        version: CXP_VERSION,
        node_id: NODE_ID.into(),
        capabilities: capabilities(),
    };
    let unsupported = Response::HelloUnsupported {
        supported_versions: vec![CXP_VERSION],
    };
    let described = Response::DescribeOk(description());
    let result = Response::ExecuteResult {
        outcome: succeeded(),
    };
    let rejected = Response::Rejected {
        code: RejectCode::CatalogMismatch,
        message: "操作目录已变化".into(),
    };
    let settled = Response::ReceiptResult {
        lookup: ReceiptLookup::Settled { receipt: receipt() },
    };
    enum_fragments!(
        book,
        "response",
        Response {
            ("hello_ok", Response::HelloOk { .. } => accepted.clone()),
            ("hello_unsupported", Response::HelloUnsupported { .. } => unsupported.clone()),
            ("describe_ok", Response::DescribeOk(_) => described.clone()),
            ("execute_result", Response::ExecuteResult { .. } => result.clone()),
            ("rejected", Response::Rejected { .. } => rejected.clone()),
            ("cancel_ok", Response::CancelOk => Response::CancelOk),
            ("receipt_result", Response::ReceiptResult { .. } => settled.clone()),
        }
    );
    for (name, request_id, message) in [
        ("hello", 1, hello),
        ("describe", 2, Request::Describe),
        ("execute", 3, execute()),
        ("cancel", 4, cancel),
        ("receipt", 5, query),
    ] {
        book.insert(
            format!("frame/request/{name}"),
            &Frame {
                request_id,
                message,
            },
        );
    }
    for (name, request_id, message) in [
        ("hello_ok", 1, accepted),
        ("hello_unsupported", 1, unsupported),
        ("describe_ok", 2, described),
        ("execute_result", 3, result),
        ("rejected", 3, rejected),
        ("cancel_ok", 4, Response::CancelOk),
        ("receipt_result", 5, settled),
    ] {
        book.insert(
            format!("frame/response/{name}"),
            &Frame {
                request_id,
                message,
            },
        );
    }
}

pub(super) fn register_all(book: &mut CaseBook) {
    structs(book);
    declarations(book);
    outcomes(book);
    messages(book);
}
