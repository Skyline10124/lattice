// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 经真实管道核对脚本进程的消息、退出状态与资源约束。

use lattice_cxp::{NodeName, act::*};
use serde_json::json;
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    process::{Child, Command, Stdio},
};

const BIN: &str = env!("CARGO_BIN_EXE_lattice-act");

#[test]
fn build_id() {
    let output = Command::new(BIN).arg(BUILD_ID_ARG).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        concat!(env!("LATTICE_BUILD_ID"), "\n").as_bytes()
    );
}

fn mount(name: &str) -> ActMount {
    serde_json::from_value(json!({
        "name":name,"records":[],"skills":[],
        "handles":[{"name":"work","kind":"Dir","effects":[],"modes":["Read"],"attributes":{}}],
        "ops":[{"handle_kind":"Dir","method":"read","params":[],"returns":{"Direct":"String"},"effects":[]}]
    })).unwrap()
}

fn start(command: ActCommand) -> Child {
    let mut child = Command::new(BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    write_message(child.stdin.as_mut().unwrap(), &command).unwrap();
    child
}

fn run(script: &str, mounts: Vec<ActMount>) -> Child {
    start(ActCommand::Run {
        script: script.into(),
        mounts,
    })
}

fn receive(child: &mut Child) -> ActRunOutput {
    read_message(child.stdout.as_mut().unwrap())
        .unwrap()
        .unwrap_or_else(|| panic!("进程提前退出：{}", child.wait().unwrap()))
}

fn reply(child: &mut Child, text: &str) {
    write_message(
        child.stdin.as_mut().unwrap(),
        &ActCallReply::Result { value: json!(text) },
    )
    .unwrap();
}

#[test]
fn describe_and_run_under_filter() {
    let mounts = vec![mount("docs"), mount("notes")];
    let output = start(ActCommand::Describe {
        mounts: mounts.clone(),
    })
    .wait_with_output()
    .unwrap();
    assert!(
        output.status.success(),
        "说明进程退出状态为 {}",
        output.status
    );
    let ActDescription::Description { text } = read_message(&mut output.stdout.as_slice())
        .unwrap()
        .unwrap();
    assert!(text.contains("class TextView:"));
    assert!(text.ends_with(
        "class notes:\n    class Dir:\n        def read(self) -> str: ...\n\n    work: notes.Dir"
    ));

    let mut child = run(
        r#"a = docs.work.read()
b = notes.work.read()
for i in range(3):
    print(regex.replace("a", "A", a) * 400000)
return [text(b).grep("ok"), a * 300000]"#,
        mounts,
    );
    for (i, (name, result)) in [("docs", "a"), ("notes", "ok\nno")].into_iter().enumerate() {
        assert_eq!(
            receive(&mut child),
            ActRunOutput::Call {
                mount: NodeName::parse(name).unwrap(),
                handle: "work".into(),
                method: "read".into(),
                arguments: json!({})
            }
        );
        if i == 0 {
            let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
            assert!(status.lines().any(|s| s == "NoNewPrivs:\t1"));
            assert!(status.lines().any(|s| s == "Seccomp:\t2"));
        }
        reply(&mut child, result);
    }
    let done = receive(&mut child);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert_eq!(
        done,
        ActRunOutput::Done {
            outcome: ActOutcome::Succeeded {
                content: ActContent {
                    value: json!(["ok\n", "a".repeat(300000)]),
                    printed: format!("{}\n", "A".repeat(400000)).repeat(3)
                }
            }
        }
    );
}

#[test]
fn memory_limit() {
    let output = run("return 'a' * 134217729", vec![])
        .wait_with_output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(MEMORY_LIMIT_EXIT_CODE),
        "退出状态为 {}",
        output.status
    );
    assert_eq!(
        output.stderr,
        "lattice-act: 超出内存上限 134217728 字节\n".as_bytes()
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn kill_running_script() {
    let mut child = run(
        "docs.work.read()\nfor i in range(1000000000):\n    x = i % 7",
        vec![mount("docs")],
    );
    assert!(matches!(receive(&mut child), ActRunOutput::Call { .. }));
    reply(&mut child, "");
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn oversized_result() {
    let mut child = run("return 'a' * (9 * 1024 * 1024)", vec![]);
    let done = receive(&mut child);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let ActRunOutput::Done {
        outcome: ActOutcome::Failed { error },
    } = done
    else {
        panic!("应交回单帧超限错误")
    };
    assert_eq!(error.code, "output_limit_exceeded");
    assert!(error.message.contains("超过单帧上限"));
}
