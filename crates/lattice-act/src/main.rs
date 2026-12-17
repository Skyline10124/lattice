// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("lattice-act 只支持 x86_64 Linux");

mod alloc;
mod globals;
mod mounts;
mod script;
mod seccomp;
mod stub;
mod text;

use lattice_cxp::{FrameError, ToolError, act::*};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    env, fmt,
    io::{self, Read, Write},
    process,
};

#[derive(Debug)]
struct ScriptError(String);

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScriptError {}

fn regex(pattern: &str) -> starlark::Result<regex::Regex> {
    regex::Regex::new(pattern)
        .map_err(|e| starlark::Error::new_other(ScriptError(format!("正则表达式无效：{e}"))))
}

fn fatal(error: impl fmt::Display) -> ! {
    let _ = writeln!(io::stderr(), "lattice-act: {error}");
    process::exit(1)
}

fn read<T: DeserializeOwned>(mut input: &mut dyn Read) -> T {
    match read_message(&mut input) {
        Ok(Some(message)) => message,
        Ok(None) => fatal("等待消息时管道已关闭"),
        Err(e) => fatal(e),
    }
}

fn send(mut output: &mut dyn Write, message: &impl Serialize) -> Result<(), FrameError> {
    write_message(&mut output, message)?;
    output.flush().map_err(FrameError::Io)
}

fn main() {
    let mut args = env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg == BUILD_ID_ARG && args.next().is_none() {
            let mut out = io::stdout().lock();
            writeln!(out, "{}", env!("LATTICE_BUILD_ID"))
                .and_then(|_| out.flush())
                .unwrap_or_else(|e| fatal(format_args!("写构建身份失败：{e}")));
            return;
        }
        eprintln!("lattice-act 仅接受无参数或 {BUILD_ID_ARG}");
        process::exit(2);
    }
    seccomp::install().unwrap_or_else(|e| fatal(format_args!("装入系统调用过滤器失败：{e}")));
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let result = match read(&mut input) {
        ActCommand::Describe { mounts } => send(
            &mut output,
            &ActDescription::Description {
                text: stub::render(&mounts),
            },
        ),
        ActCommand::Run { script, mounts } => {
            let outcome = match script::run(&script, &mounts, &mut input, &mut output) {
                Ok(content) => ActOutcome::Succeeded { content },
                Err(error) => ActOutcome::Failed { error },
            };
            let success = matches!(outcome, ActOutcome::Succeeded { .. });
            match send(&mut output, &ActRunOutput::Done { outcome }) {
                Err(e @ FrameError::FrameTooLarge { .. }) if success => send(
                    &mut output,
                    &ActRunOutput::Done {
                        outcome: ActOutcome::Failed {
                            error: ToolError::new("output_limit_exceeded", e.to_string()),
                        },
                    },
                ),
                other => other,
            }
        }
    };
    result.unwrap_or_else(|e| fatal(e));
}
