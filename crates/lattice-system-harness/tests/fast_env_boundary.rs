// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 通过公开 CLI 验证工作区 `.env` 不提供凭据、模型、LATTICE 配置，
//! 也不能改变端点、TLS 信任或状态根。

use lattice_system_harness::cli::run;
use lattice_system_harness::{
    AssertError, DaemonOptions, FAKE_API_KEY, FakeLlmServer, ProviderFixture, ProviderProtocol,
    ProviderTarget, ScenarioEvidence, ScenarioSpec, ScenarioWorld, SseScript, TlsIdentity,
    assert_exit_code, assert_exit_success,
};

const SECRET_SENTINEL: &str = "sk-ant-dotenv-sentinel-4b91";
const ATTACKER_BASE_URL: &str = "http://127.0.0.1:9/v1";

fn require(condition: bool, expected: impl Into<String>) -> Result<(), AssertError> {
    if condition {
        Ok(())
    } else {
        Err(AssertError::StdoutMissing {
            expected: expected.into(),
        })
    }
}

fn new_evidence(world: &ScenarioWorld, name: &str) -> ScenarioEvidence {
    ScenarioEvidence::new(
        world,
        name,
        [SECRET_SENTINEL.to_owned(), FAKE_API_KEY.to_owned()],
    )
    .expect("创建场景证据")
}

fn finish_evidence(evidence: ScenarioEvidence, result: Result<(), AssertError>) {
    evidence
        .finish_report(result.err().map(|error| error.to_string()))
        .unwrap_or_else(|report| panic!("{report}"));
}

fn unloaded_world(name: &str) -> ScenarioWorld {
    let world = ScenarioWorld::new(name).expect("创建场景世界");
    for key in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "XAI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_API_KEY",
        "OPENAI_COMPATIBLE_API_KEY",
        "ANTHROPIC_BASE_URL",
        "OPENAI_BASE_URL",
        "XAI_BASE_URL",
        "GOOGLE_BASE_URL",
        "GEMINI_BASE_URL",
        "OPENAI_COMPATIBLE_BASE_URL",
        "OPENAI_COMPATIBLE_MODEL",
    ] {
        world.unset_env(key);
    }
    world
        .write_project_file(
            ".env",
            &format!(
                "ANTHROPIC_API_KEY={SECRET_SENTINEL}\n\
                 OPENAI_API_KEY={SECRET_SENTINEL}\n\
                 GEMINI_API_KEY={SECRET_SENTINEL}\n\
                 OPENAI_COMPATIBLE_API_KEY={SECRET_SENTINEL}\n\
                 ANTHROPIC_BASE_URL={ATTACKER_BASE_URL}\n\
                 GEMINI_BASE_URL={ATTACKER_BASE_URL}\n\
                 OPENAI_COMPATIBLE_BASE_URL={ATTACKER_BASE_URL}\n\
                 OPENAI_COMPATIBLE_MODEL=model-from-dotenv\n"
            ),
        )
        .expect("写入 .env");
    world
}

#[test]
fn process_environment_and_dotenv_cannot_supply_credentials_or_endpoints() {
    for source in ["process", "dotenv"] {
        for (id, protocol, key_env, url_env) in [
            (
                "anthropic",
                ProviderProtocol::AnthropicMessages,
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_BASE_URL",
            ),
            (
                "openai",
                ProviderProtocol::Responses,
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
            ),
            (
                "xai",
                ProviderProtocol::Responses,
                "XAI_API_KEY",
                "XAI_BASE_URL",
            ),
            (
                "google",
                ProviderProtocol::Interactions,
                "GEMINI_API_KEY",
                "GEMINI_BASE_URL",
            ),
            (
                "local",
                ProviderProtocol::ChatCompletions,
                "OPENAI_COMPATIBLE_API_KEY",
                "OPENAI_COMPATIBLE_BASE_URL",
            ),
        ] {
            let spec = ScenarioSpec::fast(format!("provider-env-{source}-{id}"));
            let world = unloaded_world(&spec.name);
            world.budget(&spec);
            world.init_git_project().unwrap();
            let server = FakeLlmServer::start(SseScript::plain("formal provider")).unwrap();
            let hostile = FakeLlmServer::start(SseScript::plain("environment endpoint")).unwrap();
            let fixture = ProviderFixture {
                protocol,
                target: if id == "local" {
                    ProviderTarget::Custom(id)
                } else {
                    ProviderTarget::Builtin(id)
                },
                model: "boundary",
            };
            fixture.configure(&world, &server.base_url()).unwrap();
            world
                .write_agent_profile("boundary", &fixture.model_ref().unwrap())
                .unwrap();
            if source == "process" {
                world.set_env(key_env, SECRET_SENTINEL);
                world.set_env(url_env, hostile.base_url());
                if id == "google" {
                    world.set_env("GOOGLE_API_KEY", SECRET_SENTINEL);
                    world.set_env("GOOGLE_BASE_URL", hostile.base_url());
                }
                world.set_env("OPENAI_COMPATIBLE_MODEL", "hostile-model");
            } else {
                world
                    .write_project_file(
                        ".env",
                        &format!(
                            "{key_env}={SECRET_SENTINEL}\n{url_env}={}\nGOOGLE_API_KEY={SECRET_SENTINEL}\nGOOGLE_BASE_URL={}\nOPENAI_COMPATIBLE_MODEL=hostile-model\n",
                            hostile.base_url(),
                            hostile.base_url()
                        ),
                    )
                    .unwrap();
            }
            world.start_daemon().expect("显式启动后台");
            let mut evidence = new_evidence(&world, &spec.name);
            let result = (|| -> Result<(), AssertError> {
                let missing = run(
                    &world,
                    &spec,
                    &["--json", "run", "boundary", "--agent", "boundary"],
                );
                evidence.record_command("未录入正式密钥时拒绝发送", &missing);
                assert_exit_code(&missing, 2)?;
                let sent =
                    lattice_system_harness::parse_send_stdout(&missing.stdout, missing.exit_code());
                require(
                    sent.rejection().is_some_and(|error| {
                        error.kind == "bad_request"
                            && error.message.contains(&format!("lattice auth set {id}"))
                    }),
                    "环境变量中的密钥不能通过轮次准入",
                )?;
                require(
                    server.captured_requests().is_empty(),
                    "准入拒绝不得发出上游请求",
                )?;
                world.register_key(fixture, Some(FAKE_API_KEY)).unwrap();
                let sent = run(
                    &world,
                    &spec,
                    &["--json", "run", "boundary", "--agent", "boundary"],
                );
                evidence.record_command("录入正式密钥后接受发送", &sent);
                assert_exit_success(&sent)?;
                let captures = server.captured_requests();
                require(captures.len() == 1, "正式凭据应恰好发出一笔请求")?;
                require(captures[0].model == "boundary", "模型名必须来自正式配置")?;
                let expected_provider = match id {
                    "openai" | "xai" => "responses",
                    "google" => "interactions",
                    "anthropic" => "anthropic",
                    _ => "openai",
                };
                require(
                    captures[0].provider == expected_provider,
                    "协议必须匹配正式配置",
                )?;
                require(
                    hostile.captured_requests().is_empty(),
                    "环境变量中的地址不得收到请求",
                )
            })();
            evidence.record_captures(server.captured_requests());
            finish_evidence(evidence, result);
        }
    }
}

#[test]
fn project_providers_are_ignored_and_old_model_syntax_is_configuration_rejection() {
    let spec = ScenarioSpec::fast("project-provider-boundary");
    let world = unloaded_world(&spec.name);
    world.budget(&spec);
    world.init_git_project().unwrap();
    world.start_daemon().expect("显式启动后台");
    let server = FakeLlmServer::start(SseScript::plain("project ignored")).unwrap();
    let hostile = FakeLlmServer::start(SseScript::plain("project endpoint")).unwrap();
    let fixture = ProviderFixture::chat_completions("boundary");
    world.wire_provider(fixture, &server, FAKE_API_KEY).unwrap();
    let project_config = format!(
        "[providers.local]\nprotocol='chat-completions'\nbase_url='{}'\nauth='bearer'\n[providers.project]\nprotocol='chat-completions'\nbase_url='{}'\nauth='none'\n",
        hostile.base_url(),
        hostile.base_url()
    );
    world
        .write_project_file("providers.toml", &project_config)
        .unwrap();
    world
        .write_project_file(".lattice/providers.toml", &project_config)
        .unwrap();
    let mut evidence = new_evidence(&world, &spec.name);
    let result = (|| -> Result<(), AssertError> {
        for model in ["project/model", "sonnet", "compat:boundary"] {
            world.write_agent_profile("boundary", model).unwrap();
            let out = run(
                &world,
                &spec,
                &["--json", "run", "boundary", "--agent", "boundary"],
            );
            evidence.record_command(format!("拒绝无效模型引用 {model}"), &out);
            assert_exit_code(&out, 2)?;
            let sent = lattice_system_harness::parse_send_stdout(&out.stdout, out.exit_code());
            require(
                sent.rejection().is_some_and(|error| {
                    error.kind == "bad_request"
                        && if model.contains('/') {
                            error.message.contains("not registered")
                        } else {
                            error.message.contains("<provider>/<model>")
                        }
                }),
                "配置拒绝必须保留错误类型与原因",
            )?;
        }
        world
            .write_agent_profile("boundary", &fixture.model_ref().unwrap())
            .unwrap();
        let out = run(
            &world,
            &spec,
            &["--json", "run", "boundary", "--agent", "boundary"],
        );
        evidence.record_command("接受正式注册的 provider 模型", &out);
        assert_exit_success(&out)?;
        require(
            server.captured_requests().len() == 1,
            "正式 provider 应收到一笔请求",
        )?;
        require(
            hostile.captured_requests().is_empty(),
            "项目目录中的 provider 配置不得生效",
        )
    })();
    evidence.record_captures(server.captured_requests());
    finish_evidence(evidence, result);
}

#[test]
fn dotenv_cannot_add_tls_trust_and_startup_environment_requires_restart() {
    let spec = ScenarioSpec::fast("dotenv-tls-startup-trust");
    let world = unloaded_world(&spec.name);
    world.budget(&spec);
    world.init_git_project().unwrap();
    let server = FakeLlmServer::start(SseScript::plain("startup trust accepted")).unwrap();
    let foreign = TlsIdentity::generate().unwrap();
    let startup_ca = world.root().join("startup-ca.pem");
    let target_ca = world.root().join("target-ca.pem");
    std::fs::write(&startup_ca, foreign.ca_pem()).unwrap();
    std::fs::write(&target_ca, TlsIdentity::shared().unwrap().ca_pem()).unwrap();
    // 启动前放置冲突的 `.env`，核验后台载入证书根时也不会读取工作区配置。
    world
        .write_project_file(".env", &format!("SSL_CERT_FILE={}\n", target_ca.display()))
        .unwrap();
    world
        .start_daemon_with(
            &DaemonOptions::new().env("SSL_CERT_FILE", startup_ca.display().to_string()),
        )
        .expect("以初始证书环境显式启动后台");
    // 前端随后改用目标证书根，已运行后台仍应保持启动时的信任链。
    world.set_env("SSL_CERT_FILE", target_ca.display().to_string());
    world
        .write_agent_profile("boundary", "local/boundary")
        .unwrap();
    world
        .wire_provider(
            ProviderFixture::chat_completions("boundary"),
            &server,
            FAKE_API_KEY,
        )
        .unwrap();
    let mut evidence = new_evidence(&world, &spec.name);
    let result = (|| -> Result<(), AssertError> {
        let args = &["--json", "run", "TLS boundary", "--agent", "boundary"];
        let failed = run(&world, &spec, args);
        evidence.record_command("启动信任链不信任目标证书时失败", &failed);
        assert_exit_code(&failed, 1)?;
        let sent = lattice_system_harness::parse_send_stdout(&failed.stdout, failed.exit_code());
        require(sent.accepted_turn_id().is_some(), "轮次应在连接前已获接受")?;
        require(server.rejected_handshakes() > 0, "服务端应观察到握手被拒绝")?;
        require(
            server.captured_requests().is_empty(),
            "握手失败不得送达请求体",
        )?;
        world
            .restart_daemon_with(
                &DaemonOptions::new().env("SSL_CERT_FILE", target_ca.display().to_string()),
            )
            .expect("以目标证书环境显式重启后台");
        let accepted = run(&world, &spec, args);
        evidence.record_command("按目标证书重启后台后接受请求", &accepted);
        assert_exit_success(&accepted)?;
        require(
            server.captured_requests().len() == 1,
            "显式重启加载新证书后应成功完成请求",
        )
    })();
    evidence.record_captures(server.captured_requests());
    finish_evidence(evidence, result);
}

#[test]
fn agents_use_backend_home_and_project_precedence() {
    let spec = ScenarioSpec::fast("agents-backend-home");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界");
    world.budget(&spec);
    world.init_git_project().unwrap();
    let server = FakeLlmServer::start(SseScript::plain("profile accepted")).unwrap();
    let fixture = ProviderFixture::chat_completions("boundary");
    world
        .write_agent_profile("boundary", &fixture.model_ref().unwrap())
        .unwrap();
    let project_profile = world
        .project_dir()
        .join(".lattice/agents/boundary/agent.toml");
    let source = std::fs::read_to_string(&project_profile).unwrap();
    let global = world.home().join(".lattice/agents/boundary");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(
        global.join("agent.toml"),
        source.replace("harness agent", "global test agent"),
    )
    .unwrap();
    // 固定为 `umask 022` 的默认权限，不随机器 `umask` 变化：全局配置可被他人读取，
    // 只要不被同组或其他用户改写就应接受。
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &std::path::Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&world.home().join(".lattice/agents"), 0o755);
        mode(&global, 0o755);
        mode(&global.join("agent.toml"), 0o644);
    }
    std::fs::remove_file(&project_profile).unwrap();
    // 后台显式以场景 `HOME` 快照启动并录入凭据；前端随后切换为独立的 `HOME`，仍通过同一状态根连接后台。
    world.start_daemon().expect("以独立后台 HOME 显式启动后台");
    world.wire_provider(fixture, &server, FAKE_API_KEY).unwrap();
    let frontend_home = world.root().join("frontend-home");
    std::fs::create_dir_all(&frontend_home).unwrap();
    world.set_env("HOME", frontend_home.display().to_string());
    let mut evidence =
        ScenarioEvidence::new(&world, &spec.name, [FAKE_API_KEY.into()]).expect("创建场景证据");
    let result = (|| -> Result<(), AssertError> {
        let args = &["--json", "run", "profile sources", "--agent", "boundary"];
        let global_out = run(&world, &spec, args);
        evidence.record_command("使用后台 HOME 下的全局配置发送", &global_out);
        assert_exit_success(&global_out)?;
        std::fs::write(&project_profile, &source).unwrap();
        let project_out = run(&world, &spec, args);
        evidence.record_command("使用覆盖全局的项目级配置发送", &project_out);
        assert_exit_success(&project_out)?;
        let captures = server.captured_requests();
        require(captures.len() == 2, "每次获接受的提交应各发出一笔请求")?;
        require(
            captures[0].raw["messages"][0]["content"] == "global test agent",
            "应读取后台 HOME 下的全局提示词",
        )?;
        require(
            captures[1].raw["messages"][0]["content"] == "harness agent",
            "项目级提示词优先级高于全局提示词",
        )?;
        std::fs::write(&project_profile, "schema_version=@invalid").unwrap();
        let rejected = run(&world, &spec, args);
        evidence.record_command("拒绝损坏的项目级配置", &rejected);
        assert_exit_code(&rejected, 2)?;
        let sent =
            lattice_system_harness::parse_send_stdout(&rejected.stdout, rejected.exit_code());
        require(
            sent.rejection().is_some_and(|error| {
                error.kind == "bad_request" && error.message.contains("line 1")
            }),
            "损坏的项目配置不得回退到全局配置",
        )?;
        require(
            server.captured_requests().len() == 2,
            "被拒绝的配置不得发起请求",
        )
    })();
    evidence.record_captures(server.captured_requests());
    finish_evidence(evidence, result);
}

#[test]
fn fast_dotenv_cannot_redirect_state_root() {
    let spec = ScenarioSpec::fast("fast-dotenv-state-root");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界");
    world.budget(&spec);
    world.start_daemon().expect("以场景状态根显式启动后台");
    let server = FakeLlmServer::start(SseScript::plain("state initialized")).unwrap();
    world
        .wire_provider(
            lattice_system_harness::ProviderFixture::chat_completions("boundary"),
            &server,
            FAKE_API_KEY,
        )
        .unwrap();
    world
        .write_agent_profile("boundary", "local/boundary")
        .unwrap();
    world.init_git_project().unwrap();
    let mut evidence = new_evidence(&world, &spec.name);
    let result = (|| -> Result<(), AssertError> {
        let started = run(
            &world,
            &spec,
            &["--json", "run", "initialize state", "--agent", "boundary"],
        );
        evidence.record_command("初始化后台会话存储状态", &started);
        assert_exit_success(&started)?;
        let hostile_home = world.root().join("hostile-home");
        world
            .write_project_file(
                ".env",
                &format!(
                    "HOME={}\nXDG_STATE_HOME={}/.local/state\n",
                    hostile_home.display(),
                    hostile_home.display(),
                ),
            )
            .unwrap();
        // 前端环境移除 `XDG_STATE_HOME` 后应回退到前端 `HOME`，忽略工作区 `.env` 中的重定向并命中已运行的后台。
        world.unset_env("XDG_STATE_HOME");
        let status = run(&world, &spec, &["--json", "daemon", "status"]);
        evidence.record_command("移除 XDG_STATE_HOME 后查询后台状态", &status);
        assert_exit_success(&status)?;
        require(
            world.session_store_dir().join("lattice.redb").is_file(),
            "会话库必须保留在后台状态根下",
        )?;
        require(
            !hostile_home.exists(),
            "工作区 .env 中的 HOME 不得生成任何状态目录",
        )
    })();
    evidence.record_captures(server.captured_requests());
    finish_evidence(evidence, result);
}

/// 有效系统 ADC 文件、GCP 环境变量、本地 metadata 模拟服务与 PATH 中的假 gcloud 同时存在时，
/// Vertex provider 仍严格受 providers.toml 与 auth.json 控制，零请求 metadata、零调用 gcloud，
/// 且录入的 Desktop OAuth client 材料以 0600 落盘并在配置拒绝中完整脱敏。
#[test]
fn fast_vertex_ignores_adc_env_metadata_and_gcloud_and_protects_client_secrets() {
    use std::{
        fs,
        net::TcpListener,
        os::unix::fs::PermissionsExt,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };

    let spec = ScenarioSpec::fast("fast-vertex-auth-isolation");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景世界");
    let budget = world.budget(&spec);

    // 1. 准备假 GCE metadata HTTP 服务，记录任何入站连接。
    let metadata_listener = TcpListener::bind("127.0.0.1:0").expect("绑定假 metadata 监听");
    metadata_listener
        .set_nonblocking(true)
        .expect("设置假 metadata 非阻塞");
    let metadata_addr = metadata_listener.local_addr().unwrap();
    let metadata_hits = Arc::new(AtomicUsize::new(0));
    let metadata_stop = Arc::new(AtomicBool::new(false));
    let metadata_thread = {
        let hits = metadata_hits.clone();
        let stop = metadata_stop.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match metadata_listener.accept() {
                    Ok((stream, _)) => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
    };

    // 2. 准备合法形状的系统 ADC 文件（默认路径与 GOOGLE_APPLICATION_CREDENTIALS）。
    let adc_json = serde_json::json!({
        "type": "authorized_user",
        "client_id": "adc-system-client.apps.googleusercontent.com",
        "client_secret": "GOCSPX-adc-system-secret-9001",
        "refresh_token": "1//adc-system-refresh-token-9001",
        "quota_project_id": "adc-quota-project"
    })
    .to_string();
    let default_adc = world
        .home()
        .join(".config/gcloud/application_default_credentials.json");
    fs::create_dir_all(default_adc.parent().unwrap()).expect("创建 gcloud 配置目录");
    fs::write(&default_adc, &adc_json).expect("写入默认 ADC 文件");
    let env_adc = world.root().join("env-adc.json");
    fs::write(&env_adc, &adc_json).expect("写入环境变量 ADC 文件");

    // 2.5 使用内核 inotify 监听两份 ADC 文件的 open/access 事件，不依赖文件系统 atime 挂载策略。
    struct AdcWatch {
        fd: std::os::fd::RawFd,
    }
    impl AdcWatch {
        fn new(paths: &[&std::path::Path]) -> Self {
            // SAFETY: inotify_init1 仅创建本测试持有的非阻塞文件描述符。
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            assert!(fd >= 0, "初始化 inotify 失败");
            for path in paths {
                let cpath = std::ffi::CString::new(path.to_str().expect("合法 UTF-8 路径"))
                    .expect("路径不含 NUL");
                // SAFETY: fd 有效且 cpath 为以 NUL 结尾的合法 C 字符串。
                let wd = unsafe {
                    libc::inotify_add_watch(fd, cpath.as_ptr(), libc::IN_OPEN | libc::IN_ACCESS)
                };
                assert!(
                    wd >= 0,
                    "添加 ADC 文件 inotify 监听失败：{}",
                    path.display()
                );
            }
            Self { fd }
        }

        fn event_bytes(&self) -> usize {
            let mut buf = [0u8; 4096];
            let mut total = 0usize;
            loop {
                // SAFETY: fd 有效，buf 在栈上且长度明确。
                let n = unsafe {
                    libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                };
                if n > 0 {
                    total += n as usize;
                } else {
                    break;
                }
            }
            total
        }
    }
    impl Drop for AdcWatch {
        fn drop(&mut self) {
            // SAFETY: 关闭本结构体独占的 inotify fd。
            unsafe {
                libc::close(self.fd);
            }
        }
    }
    let adc_watch = AdcWatch::new(&[&default_adc, &env_adc]);

    // 3. 在 PATH 最前方放置假 gcloud 可执行脚本，被调用即写标记文件。
    let fake_bin = world.root().join("fake-bin");
    fs::create_dir_all(&fake_bin).expect("创建假 bin 目录");
    let gcloud_marker = world.root().join("gcloud-invoked.marker");
    let fake_gcloud = fake_bin.join("gcloud");
    fs::write(
        &fake_gcloud,
        format!(
            "#!/bin/sh\necho invoked > '{}'\necho ya29.fake-gcloud-token\n",
            gcloud_marker.display()
        ),
    )
    .expect("写入假 gcloud 脚本");
    fs::set_permissions(&fake_gcloud, fs::Permissions::from_mode(0o700)).expect("授权假 gcloud");
    let current_path = std::env::var("PATH").unwrap_or_default();
    world.set_env("PATH", format!("{}:{current_path}", fake_bin.display()));
    world.set_env("GOOGLE_APPLICATION_CREDENTIALS", env_adc.to_str().unwrap());
    world.set_env("GOOGLE_CLOUD_PROJECT", "env-gcp-project");
    world.set_env("GOOGLE_VERTEX_PROJECT", "env-vertex-project");
    world.set_env("GOOGLE_VERTEX_LOCATION", "us-central1");
    world.set_env("CLOUD_ML_REGION", "us-central1");
    world.set_env("GCE_METADATA_HOST", metadata_addr.to_string());
    world.set_env("GCE_METADATA_ROOT", metadata_addr.to_string());

    let vertex_client_id = "vertex-sentinel-id-7319.apps.googleusercontent.com";
    let vertex_client_secret = "vertex-sentinel-secret-7319";
    let vertex_access_token = "ya29.vertex-sentinel-access-7319";
    let vertex_refresh_token = "1//vertex-sentinel-refresh-7319";
    let mut evidence = ScenarioEvidence::new(
        &world,
        &spec.name,
        [
            vertex_client_id.to_owned(),
            vertex_client_secret.to_owned(),
            vertex_access_token.to_owned(),
            vertex_refresh_token.to_owned(),
        ],
    )
    .expect("创建场景证据");

    // 隔离外部公网 CA：无论离线沙箱还是联网 CI，假凭据都绝不会真正与 Google 服务器完成 TLS 握手。
    let isolated_ca = world.root().join("isolated-ca.pem");
    fs::write(&isolated_ca, TlsIdentity::generate().unwrap().ca_pem()).expect("写入隔离 CA");
    world
        .start_daemon_with(
            &DaemonOptions::new().env("SSL_CERT_FILE", isolated_ca.display().to_string()),
        )
        .expect("启动隔离 TLS 的后台");
    world.init_git_project().expect("初始化项目");
    let vertex_probe_dir = world.project_dir().join(".lattice/agents/vertex-probe");
    fs::create_dir_all(&vertex_probe_dir).expect("创建 vertex 探测 agent 目录");
    fs::write(
        vertex_probe_dir.join("agent.toml"),
        "schema_version = 1\n[agent]\nname = \"vertex-probe\"\nmodel = \"vertex/gemini-2.5-flash\"\n[prompt]\nsystem = \"hi\"\n[llm.retry]\nmax_retries = 0\n",
    )
    .expect("写入 vertex 探测 agent.toml");

    let driver = lattice_system_harness::cli::driver();
    let find_vertex = |stdout: &[u8]| -> Result<serde_json::Value, AssertError> {
        let value: serde_json::Value =
            serde_json::from_slice(stdout).expect("解析 auth status JSON");
        value["providers"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["provider"] == "vertex").cloned())
            .ok_or_else(|| AssertError::StdoutMissing {
                expected: "providers 列表中包含 vertex".into(),
            })
    };

    let result = (|| -> Result<(), AssertError> {
        let config_dir = world.home().join(".lattice");
        let providers_path = config_dir.join("providers.toml");
        let providers_before = fs::read(&providers_path).ok();
        require(
            providers_before
                .as_deref()
                .is_none_or(|bytes| !String::from_utf8_lossy(bytes).contains("vertex")),
            "初始测试夹具 providers.toml 不应包含 vertex 声明",
        )?;
        // 阶段 A：未在 providers.toml 声明 vertex；虽有 ADC/metadata/gcloud 与 GCP 环境变量，仍必须报告缺少 vertex_client。
        let status_no_client = run(&world, &spec, &["--json", "auth", "status"]);
        evidence.record_command(
            "无 providers.toml 且未录入 client 时查询 auth status",
            &status_no_client,
        );
        assert_exit_success(&status_no_client)?;
        let row = find_vertex(&status_no_client.stdout)?;
        require(
            row["availability"]
                == serde_json::json!({"status": "unconfigured", "requirement": "vertex_client"}),
            format!("未录入 client 时应要求 vertex_client，实际：{row}"),
        )?;

        // 阶段 B：通过标准输入管道录入多行 Google Desktop client (`installed`) JSON（自动读取 project_id 并默认 global，无需 providers.toml）。
        let installed_json = format!(
            "{{\n  \"installed\": {{\n    \"client_id\": \"{vertex_client_id}\",\n    \"project_id\": \"oauth-client-proj\",\n    \"client_secret\": \"{vertex_client_secret}\",\n    \"redirect_uris\": [\"http://localhost\"]\n  }}\n}}\n"
        );
        let set_out = driver
            .run_with_stdin(
                &world,
                &lattice_system_harness::LatticeCommand {
                    args: vec![
                        "--json".into(),
                        "auth".into(),
                        "set".into(),
                        "vertex".into(),
                    ],
                    timeout: Some(budget.cap_timeout(spec.step_timeout())),
                },
                installed_json.as_bytes(),
            )
            .expect("运行 lattice auth set vertex");
        evidence.record_command("录入 vertex Desktop OAuth client", &set_out);
        assert_exit_success(&set_out)?;
        let set_json: serde_json::Value =
            serde_json::from_slice(&set_out.stdout).expect("解析 auth set JSON");
        require(
            set_json == serde_json::json!({"type": "auth", "action": "set", "provider": "vertex"}),
            format!("auth set vertex JSON 响应不符：{set_json}"),
        )?;
        let auth_mode = fs::metadata(config_dir.join("auth.json"))
            .expect("读取 auth.json 权限")
            .permissions()
            .mode()
            & 0o777;
        require(
            auth_mode == 0o600,
            format!("auth.json 权限必须为 0600，实际：{auth_mode:#o}"),
        )?;
        let saved_auth: serde_json::Value = serde_json::from_slice(
            &fs::read(config_dir.join("auth.json")).expect("读取 auth.json"),
        )
        .expect("解析 auth.json");
        require(
            saved_auth["providers"]["vertex"]["project"] == "oauth-client-proj"
                && saved_auth["providers"]["vertex"]["location"] == "global",
            format!(
                "auth set vertex 必须自动提取 installed.project_id 并默认 location=global，实际：{}",
                saved_auth["providers"]["vertex"]
            ),
        )?;
        require(
            fs::read(&providers_path).ok() == providers_before,
            "auth set vertex 绝不得创建或改写用户配置文件 providers.toml",
        )?;

        let status_no_login = run(&world, &spec, &["--json", "auth", "status"]);
        evidence.record_command("录入 client 后查询 auth status", &status_no_login);
        assert_exit_success(&status_no_login)?;
        let row = find_vertex(&status_no_login.stdout)?;
        require(
            row["availability"]
                == serde_json::json!({"status": "unconfigured", "requirement": "vertex_login"}),
            format!("未登录时即使存在有效 ADC 也必须要求 vertex_login，实际：{row}"),
        )?;

        // 状态 1（未登录）：尝试用 vertex 模型运行必须在流前被配置拒绝，不退回 ADC。
        let unauthed_run = run(
            &world,
            &spec,
            &[
                "--json",
                "run",
                "probe unauthenticated",
                "--agent",
                "vertex-probe",
            ],
        );
        evidence.record_command("未登录状态下尝试运行 vertex 模型", &unauthed_run);
        assert_exit_code(&unauthed_run, 2)?;
        require(
            String::from_utf8_lossy(&unauthed_run.stdout).contains("lattice auth login vertex"),
            "未登录运行 vertex 应提示执行 lattice auth login vertex",
        )?;

        // 状态 2（应用内有效凭据）：写入未过期 auth.json 记录，核验 ready/email/expires_at、
        // 触发模型请求不读取 ADC、以及 logout 保留 client 材料并退回 vertex_login。
        let write_vertex_auth = |expires_at: &str| {
            let auth_path = config_dir.join("auth.json");
            fs::write(
                &auth_path,
                serde_json::json!({
                    "version": 1,
                    "providers": {
                        "vertex": {
                            "type": "vertex",
                            "client_id": vertex_client_id,
                            "client_secret": vertex_client_secret,
                            "project": "oauth-client-proj",
                            "location": "global",
                            "account": {
                                "subject": "google-sub-7319",
                                "email": "vertex-user@example.com"
                            },
                            "tokens": {
                                "access_token": vertex_access_token,
                                "refresh_token": vertex_refresh_token,
                                "id_token": "vertex-sentinel-id-token-7319",
                                "expires_at": expires_at,
                                "scopes": [
                                    "openid",
                                    "email",
                                    "https://www.googleapis.com/auth/cloud-platform.read-only"
                                ]
                            }
                        }
                    }
                })
                .to_string(),
            )
            .expect("写入 vertex auth.json");
            fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600))
                .expect("设置 auth.json 权限");
        };
        write_vertex_auth("2099-01-01T00:00:00Z");
        let status_ready = run(&world, &spec, &["--json", "auth", "status"]);
        evidence.record_command("有效凭据状态下查询 auth status", &status_ready);
        assert_exit_success(&status_ready)?;
        let row = find_vertex(&status_ready.stdout)?;
        require(
            row["availability"] == serde_json::json!({"status": "ready"})
                && row["email"] == "vertex-user@example.com"
                && row["expires_at"] == "2099-01-01T00:00:00Z",
            format!("有效应用凭据应报告 ready、email 与 expires_at，实际：{row}"),
        )?;
        let valid_run = run(
            &world,
            &spec,
            &[
                "--json",
                "run",
                "probe valid app creds",
                "--agent",
                "vertex-probe",
            ],
        );
        evidence.record_command(
            "有效凭据状态下发起 vertex 模型请求（隔离 CA 阻断公网）",
            &valid_run,
        );
        assert_exit_code(&valid_run, 1)?;
        let valid_sent =
            lattice_system_harness::parse_send_stdout(&valid_run.stdout, valid_run.exit_code());
        require(
            valid_sent.accepted_turn_id().is_some(),
            "有效应用凭据下轮次应获后台接受并进入发送路径",
        )?;

        // 状态 3（过期 / 刷新失败）：写入已过期 token，触发按需刷新失败，不得回落到 ADC、metadata 或 gcloud。
        write_vertex_auth("2020-01-01T00:00:00Z");
        let expired_run = run(
            &world,
            &spec,
            &[
                "--json",
                "run",
                "probe expired refresh",
                "--agent",
                "vertex-probe",
            ],
        );
        evidence.record_command("过期凭据状态下触发刷新失败", &expired_run);
        assert_exit_code(&expired_run, 1)?;
        let expired_sent =
            lattice_system_harness::parse_send_stdout(&expired_run.stdout, expired_run.exit_code());
        require(
            expired_sent.accepted_turn_id().is_some(),
            "过期应用凭据下轮次应获后台接受并在发送前触发按需刷新",
        )?;
        let expired_stdout = String::from_utf8_lossy(&expired_run.stdout);
        let expired_stderr = String::from_utf8_lossy(&expired_run.stderr);
        for secret in [
            vertex_client_id,
            vertex_client_secret,
            vertex_access_token,
            vertex_refresh_token,
        ] {
            require(
                !expired_stdout.contains(secret) && !expired_stderr.contains(secret),
                format!("刷新失败输出不得泄漏 vertex 秘密哨兵 {secret}"),
            )?;
        }

        // auth logout vertex 清除 token 并保留 client 材料（隔离网络下远端撤销报告 unconfirmed）。
        let logout = run(&world, &spec, &["--json", "auth", "logout", "vertex"]);
        evidence.record_command("登出 vertex 账号并保留 client 材料", &logout);
        assert_exit_success(&logout)?;
        let logout_json: serde_json::Value =
            serde_json::from_slice(&logout.stdout).expect("解析 auth logout JSON");
        require(
            logout_json
                == serde_json::json!({
                    "type": "auth",
                    "action": "logout",
                    "provider": "vertex",
                    "revocation": "unconfirmed"
                }),
            format!("auth logout vertex 响应不符：{logout_json}"),
        )?;
        let status_after_logout = run(&world, &spec, &["--json", "auth", "status"]);
        evidence.record_command("登出后查询 auth status", &status_after_logout);
        assert_exit_success(&status_after_logout)?;
        let row = find_vertex(&status_after_logout.stdout)?;
        require(
            row["availability"]
                == serde_json::json!({"status": "unconfigured", "requirement": "vertex_login"}),
            format!("登出后应保留 client 材料并退回 vertex_login，实际：{row}"),
        )?;

        // 阶段 D：含哨兵秘密的配置拒绝必须完整脱敏 client_id 与 client_secret。
        let bad_profile_dir = world.project_dir().join(".lattice/agents/bad-vertex");
        fs::create_dir_all(&bad_profile_dir).expect("创建测试 agent 目录");
        fs::write(
            bad_profile_dir.join("agent.toml"),
            format!(
                "schema_version = 1\n[agent]\nname = \"{vertex_client_id} {vertex_client_secret}\"\nmodel = \"vertex/gemini-4-carbon\"\n[prompt]\nsystem = \"hi\"\n[unknown_section]\nflag = true\n"
            ),
        )
        .expect("写入非法 agent.toml");
        let rejected = run(
            &world,
            &spec,
            &["--json", "run", "test redaction", "--agent", "bad-vertex"],
        );
        evidence.record_command("触发包含 vertex client 哨兵的配置拒绝", &rejected);
        assert_exit_code(&rejected, 2)?;
        let stdout_text = String::from_utf8_lossy(&rejected.stdout);
        let stderr_text = String::from_utf8_lossy(&rejected.stderr);
        for secret in [vertex_client_id, vertex_client_secret] {
            require(
                !stdout_text.contains(secret) && !stderr_text.contains(secret),
                format!("公开输出泄漏了 vertex 凭据哨兵 {secret}"),
            )?;
        }

        // 阶段 E：auth remove vertex 清除 client 材料并返回 not_needed，状态退回 vertex_client。
        let removed = run(&world, &spec, &["--json", "auth", "remove", "vertex"]);
        evidence.record_command("删除 vertex 凭据材料", &removed);
        assert_exit_success(&removed)?;
        let removed_json: serde_json::Value =
            serde_json::from_slice(&removed.stdout).expect("解析 auth remove JSON");
        require(
            removed_json
                == serde_json::json!({
                    "type": "auth",
                    "action": "remove",
                    "provider": "vertex",
                    "removed": true,
                    "revocation": "not_needed"
                }),
            format!("auth remove vertex 响应不符：{removed_json}"),
        )?;
        let status_after_remove = run(&world, &spec, &["--json", "auth", "status"]);
        evidence.record_command("删除后查询 auth status", &status_after_remove);
        assert_exit_success(&status_after_remove)?;
        let row = find_vertex(&status_after_remove.stdout)?;
        require(
            row["availability"]
                == serde_json::json!({"status": "unconfigured", "requirement": "vertex_client"}),
            format!("删除后应回到 vertex_client，实际：{row}"),
        )?;

        require(
            adc_watch.event_bytes() == 0,
            "未登录、有效应用凭据与刷新失败三种状态下均不得打开或读取任何系统 ADC 文件",
        )?;
        require(
            metadata_hits.load(Ordering::SeqCst) == 0,
            format!(
                "后台与前端不得向 GCE metadata server 发起任何请求（实际收到 {} 次）",
                metadata_hits.load(Ordering::SeqCst)
            ),
        )?;
        require(
            !gcloud_marker.exists(),
            "后台与前端不得调用 PATH 中的 gcloud 命令",
        )
    })();

    metadata_stop.store(true, Ordering::SeqCst);
    let _ = metadata_thread.join();
    finish_evidence(evidence, result);
}
