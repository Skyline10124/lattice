// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 按轮冻结 CXP 挂载，在独立进程中运行脚本，按顺序记录并转发子调用。

use super::tools::{Subcalls, ToolExecutor, ToolSpec, TurnTools};
use crate::{config_rejection::ConfigRejection, session::ApiError};
use lattice_conversation::{
    SessionId, SubcallDispatch, SubcallOutcome, ToolError, ToolOutcome, canonical_json,
};
use lattice_cxp::{
    CXP_VERSION, CallId, FrameError, ToolError as CxpError,
    act::{
        ActCallReply, ActCommand, ActDescription, ActMount, ActOutcome, ActRunOutput, BUILD_ID_ARG,
        MEMORY_LIMIT_EXIT_CODE, write_message,
    },
    decode_frame_len, parse_node_names,
};
use lattice_cxp_gateway::{CxpGateway, CxpMount};
use lattice_llm::auth::AuthStore;
use lattice_session::store::{MAX_TOOL_CONTENT_BYTES, StartedInvocation};
use serde_json::{Value, json};
use std::{
    ops::ControlFlow::{self, Break, Continue},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::{Instant, sleep, sleep_until, timeout_at},
};

const MAX_SUBCALLS: u32 = 256;

pub(crate) struct ActExecutor {
    gateway: Arc<CxpGateway>,
    path: Result<PathBuf, String>,
    auth: Option<AuthStore>,
}

impl ActExecutor {
    pub(crate) fn new(gateway: Arc<CxpGateway>, build_id: &str, auth: Option<AuthStore>) -> Self {
        let path = check_build(build_id);
        if let Err(reason) = &path {
            tracing::warn!("{}", ConfigRejection::new(reason, auth.as_ref()));
        }
        Self {
            gateway,
            path,
            auth,
        }
    }
}

fn check_build(build_id: &str) -> Result<PathBuf, String> {
    let path = std::env::current_exe()
        .map_err(|e| format!("无法定位后台同目录的 lattice-act：{e}"))?
        .with_file_name("lattice-act");
    // 程序缺失时不派生进程，避免短暂继承同进程其他后台实例持有的文件锁。
    if let Ok(false) = path.try_exists() {
        return Err(format!("后台同目录缺少脚本程序 {}", path.display()));
    }
    let output = std::process::Command::new(&path)
        .env_clear()
        .arg(BUILD_ID_ARG)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("无法读取 {} 的构建身份：{e}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "读取 {} 的构建身份失败：{}",
            path.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let actual = stdout.trim_end_matches('\n');
    if actual != build_id {
        return Err(format!(
            "{} 的构建身份 {actual:?} 与后台 {build_id:?} 不符",
            path.display()
        ));
    }
    Ok(path)
}

#[derive(Default)]
struct ActTurn {
    specs: Vec<ToolSpec>,
    path: PathBuf,
    mounts: Vec<CxpMount>,
    script_mounts: Vec<ActMount>,
}

#[async_trait::async_trait]
impl ToolExecutor for ActExecutor {
    async fn open_turn(
        &self,
        _: SessionId,
        node_names: &[String],
    ) -> Result<Box<dyn TurnTools>, ApiError> {
        if node_names.is_empty() {
            return Ok(Box::new(ActTurn::default()));
        }
        let reject = |reason: &str| {
            ApiError::Configuration(ConfigRejection::new(reason, self.auth.as_ref()))
        };
        let path = self.path.as_ref().map_err(|reason| reject(reason))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let names = parse_node_names(node_names).map_err(|e| reject(&e.to_string()))?;
        let mounts = self
            .gateway
            .open(&names, deadline)
            .await
            .map_err(|e| reject(&e.to_string()))?;
        let mut script_mounts = Vec::with_capacity(mounts.len());
        let mut identities = Vec::with_capacity(mounts.len());
        for mount in &mounts {
            let desc = mount.description();
            let catalog = desc.catalog();
            script_mounts.push(ActMount {
                name: mount.name().clone(),
                handles: catalog.environment_summary().handles().to_vec(),
                ops: catalog.ops().to_vec(),
                records: catalog.records().to_vec(),
                skills: desc.skills().to_vec(),
            });
            identities.push(json!({
                "name": mount.name(),
                "node_id": mount.node_id(),
                "catalog_digest": catalog.digest(),
            }));
        }
        let mut child = spawn(path).map_err(|e| reject(&e))?;
        let rendered = timeout_at(deadline, async {
            write(
                &mut child,
                &ActCommand::Describe {
                    mounts: script_mounts.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            let ActDescription::Description { text } =
                read(&mut child).await.map_err(|e| e.to_string())?;
            let status = child.wait().await.map_err(|e| e.to_string())?;
            if !status.success() {
                return Err(status.to_string());
            }
            Ok(text)
        })
        .await
        .unwrap_or_else(|_| Err("准备超时".into()));
        let description = match rendered {
            Ok(text) => text,
            Err(reason) => {
                let _ = child.kill().await;
                return Err(reject(&format!("lattice-act 渲染说明失败：{reason}")));
            }
        };
        let spec = ToolSpec {
            name: "act".into(),
            description,
            input_schema: json!({
                "type": "object",
                "properties": {"script": {"type": "string"}},
                "required": ["script"],
                "additionalProperties": false,
            }),
            tool_identity: canonical_json(&json!({"cxp_version":CXP_VERSION,"mounts":identities})),
        };
        Ok(Box::new(ActTurn {
            specs: vec![spec],
            path: path.clone(),
            mounts,
            script_mounts,
        }))
    }
}

fn spawn(path: &Path) -> Result<Child, String> {
    Command::new(path)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("无法启动 {}：{e}", path.display()))
}

async fn write(child: &mut Child, message: &impl serde::Serialize) -> Result<(), FrameError> {
    let mut frame = Vec::new();
    write_message(&mut frame, message)?;
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&frame)
        .await
        .map_err(FrameError::Io)
}

async fn read<T: serde::de::DeserializeOwned>(child: &mut Child) -> Result<T, FrameError> {
    let stdout = child.stdout.as_mut().unwrap();
    let mut prefix = [0; 4];
    stdout
        .read_exact(&mut prefix)
        .await
        .map_err(FrameError::Io)?;
    let mut body = vec![0; decode_frame_len(prefix)?];
    stdout.read_exact(&mut body).await.map_err(FrameError::Io)?;
    serde_json::from_slice(&body).map_err(FrameError::Decode)
}

fn failed(code: &str, message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::Failed(ToolError {
        code: code.into(),
        message: message.into(),
    })
}

#[async_trait::async_trait]
impl TurnTools for ActTurn {
    fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    async fn execute(
        &self,
        started: StartedInvocation,
        _: &str,
        mut arguments: Value,
        subcalls: Subcalls,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
    ) -> ToolOutcome {
        let Some(Value::String(script)) = arguments
            .as_object_mut()
            .filter(|obj| obj.len() == 1)
            .and_then(|obj| obj.remove("script"))
        else {
            return failed("invalid_arguments", "act 参数只能包含字符串字段 script");
        };
        let mut child = match spawn(&self.path) {
            Ok(child) => child,
            Err(e) => return failed("act_runtime_error", e),
        };
        let command = ActCommand::Run {
            script,
            mounts: self.script_mounts.clone(),
        };
        let mut next = exchange(&mut child, &command, &cancel, deadline).await;
        let mut count = 0;
        let outcome = loop {
            let (mount, handle, method, arguments) = match next {
                Continue(call) => call,
                Break(outcome) => break outcome,
            };
            let reply = if count == MAX_SUBCALLS {
                ActCallReply::Error {
                    error: CxpError::new(
                        "subcall_limit_exceeded",
                        format!("超出每次 act {MAX_SUBCALLS} 个子调用的上限"),
                    ),
                }
            } else {
                let Some(node) = self.mounts.iter().find(|m| m.name() == &mount) else {
                    break failed(
                        "act_runtime_error",
                        format!("未知 CXP 挂载 {}", mount.as_str()),
                    );
                };
                let dispatch = SubcallDispatch::new(
                    mount.as_str().into(),
                    handle.clone(),
                    method.clone(),
                    &arguments,
                );
                let Ok(ordinal) = subcalls.dispatch(dispatch).await else {
                    break ToolOutcome::Indeterminate;
                };
                count = ordinal + 1;
                let call_id = CallId {
                    invocation_id: started.binding().invocation_id.to_string(),
                    ordinal,
                };
                let result = node
                    .call(call_id, &handle, &method, arguments, deadline, &cancel)
                    .await;
                if subcalls
                    .settle(ordinal, result.outcome.clone(), result.effects)
                    .await
                    .is_err()
                {
                    break ToolOutcome::Indeterminate;
                }
                let expired = |kind: &str| {
                    failed(
                        "result_unavailable",
                        format!(
                            "子调用 {ordinal} {}.{handle}.{method} 的结局为 {kind}，回执已过期",
                            mount.as_str()
                        ),
                    )
                };
                match result.outcome {
                    SubcallOutcome::Indeterminate => break ToolOutcome::Indeterminate,
                    _ if cancel.load(Ordering::Acquire) => break ToolOutcome::Cancelled,
                    SubcallOutcome::Deadline => break ToolOutcome::Deadline,
                    _ if Instant::now() >= deadline => break ToolOutcome::Deadline,
                    SubcallOutcome::Succeeded { .. } => match result.content {
                        Some(value) => ActCallReply::Result { value },
                        None => break expired("Succeeded"),
                    },
                    SubcallOutcome::Failed { error: None } => break expired("Failed"),
                    SubcallOutcome::Failed { error: Some(error) } => ActCallReply::Error {
                        error: CxpError::new(error.code, error.message),
                    },
                    SubcallOutcome::Cancelled => ActCallReply::Error {
                        error: CxpError::new("cancelled", "节点已取消操作"),
                    },
                }
            };
            next = exchange(&mut child, &reply, &cancel, deadline).await;
        };
        if child.id().is_some() {
            let _ = child.kill().await;
        }
        outcome
    }
}

// 只中断与脚本进程的通信。分发、在途结算与两次必要写入都须等到完成。
async fn exchange(
    child: &mut Child,
    message: &impl serde::Serialize,
    cancel: &AtomicBool,
    deadline: Instant,
) -> ControlFlow<ToolOutcome, (lattice_cxp::NodeName, String, String, Value)> {
    let cancelled = async {
        while !cancel.load(Ordering::Acquire) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let result = tokio::select! {
        biased;
        _ = cancelled => Break(ToolOutcome::Cancelled),
        _ = sleep_until(deadline) => Break(ToolOutcome::Deadline),
        result = async {
            let frame = match write(child, message).await {
                Ok(()) => read(child).await,
                Err(error) => Err(error),
            };
            match frame {
                Ok(ActRunOutput::Call { mount, handle, method, arguments }) => {
                    Continue((mount, handle, method, arguments))
                }
                terminal => Break(finish(child, terminal).await),
            }
        } => result,
    };
    // 两次轮询之间可能收到取消，分发下一次子调用或采纳脚本结局前再核对。
    if cancel.load(Ordering::Acquire) {
        Break(ToolOutcome::Cancelled)
    } else if Instant::now() >= deadline {
        Break(ToolOutcome::Deadline)
    } else {
        result
    }
}

async fn finish(child: &mut Child, frame: Result<ActRunOutput, FrameError>) -> ToolOutcome {
    drop(child.stdin.take());
    let status = match child.wait().await {
        Ok(status) => status,
        Err(e) => {
            return failed(
                "act_runtime_error",
                format!("无法读取 lattice-act 退出状态：{e}"),
            );
        }
    };
    if status.code() == Some(MEMORY_LIMIT_EXIT_CODE) {
        return failed("memory_limit_exceeded", "lattice-act 超出内存上限");
    }
    match frame {
        Ok(ActRunOutput::Done { outcome }) if status.success() => match outcome {
            ActOutcome::Failed { error } => failed(&error.code, error.message),
            ActOutcome::Succeeded { content } => {
                let content = serde_json::to_value(content).expect("脚本交回载荷可编码为 JSON");
                if canonical_json(&content).len() > MAX_TOOL_CONTENT_BYTES {
                    failed(
                        "output_limit_exceeded",
                        format!("act 返回内容超过 {MAX_TOOL_CONTENT_BYTES} 字节"),
                    )
                } else {
                    ToolOutcome::Succeeded(content)
                }
            }
        },
        _ => failed(
            "act_runtime_error",
            format!("lattice-act 未正常完成，退出状态为 {status}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn invalid_build_rejects_selected_nodes_before_gateway_open() {
        let executor = ActExecutor {
            gateway: Arc::new(CxpGateway::new(
                None,
                lattice_store::StateLayout::in_state_root(Path::new("/tmp")),
                rustix::process::geteuid().as_raw(),
            )),
            path: Err("构建身份不符".into()),
            auth: None,
        };
        let result = executor
            .open_turn(
                SessionId::parse("00000000000000000000000000000001").unwrap(),
                &["notes".into()],
            )
            .await;
        assert!(
            matches!(result, Err(ApiError::Configuration(reason)) if reason.to_string() == "构建身份不符")
        );
    }
}
