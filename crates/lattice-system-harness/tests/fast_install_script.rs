// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 安装脚本经真实 tar、SHA-256 与三个发布二进制运行；下载和 systemctl 留在隔离夹具内。

mod support;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

use lattice_system_harness::{
    CommandOutcome, LatticeDaemonDriver, LatticeDriver, RunningCommand, ScenarioEvidence,
    ScenarioSpec, ScenarioWorld, assert_exit_code, assert_stderr_contains,
};

const BINARIES: [&str; 3] = ["lattice", "lattice-daemon", "lattice-act"];
const ARCHIVE: &str = "lattice-nightly-x86_64-unknown-linux-gnu.tar.gz";
const FAKE_CURL: &str = r#"#!/bin/sh
set -eu
output=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output|-o) output=$2; shift 2 ;;
        --retry|--connect-timeout|--max-time|--proto) shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
case "$url" in
    https://github.com/Skyline10124/lattice/releases/download/nightly/*) ;;
    *) printf '未知下载地址：%s\n' "$url" >&2; exit 99 ;;
esac
printf '%s\n' "$url" >> "$FIXTURE_ROOT/download.log"
if [ "${DOWNLOAD_MODE:-}" = failed ]; then exit 22; fi
file=${url##*/}
cp "$FIXTURE_ROOT/release/$file" "$output"
case "${DOWNLOAD_MODE:-}:$file" in
    corrupt:*.tar.gz) printf '损坏\n' >> "$output" ;;
    missing:SHA256SUMS) sed -i '/tar.gz/d' "$output" ;;
esac
"#;

const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FIXTURE_ROOT/systemctl.log"
case "$*" in
    '--user show-environment') exit "${MANAGER_EXIT:-0}" ;;
    '--user daemon-reload') exit "${RELOAD_EXIT:-0}" ;;
    '--user enable '*) test -f "$3" ;;
    '--user restart lattice.service') exit 0 ;;
    *) printf '未知 systemctl 参数：%s\n' "$*" >&2; exit 99 ;;
esac
"#;

fn executable(path: &Path, contents: &str) {
    support::write_executable_script(path, contents.as_bytes()).expect("写入夹具脚本失败");
}

fn run(
    command: Command,
    world: &ScenarioWorld,
    spec: &ScenarioSpec,
    evidence: &mut ScenarioEvidence,
) -> Result<CommandOutcome, String> {
    let outcome = RunningCommand::spawn(command)
        .map_err(|error| error.to_string())?
        .wait(Some(world.budget(spec).cap_timeout(spec.step_timeout())))
        .map_err(|error| error.to_string())?;
    evidence.record_command("执行安装场景命令", &outcome);
    Ok(outcome)
}

struct InstallRig {
    script: PathBuf,
    bin: PathBuf,
    temporary: PathBuf,
}

impl InstallRig {
    fn new(
        world: &ScenarioWorld,
        spec: &ScenarioSpec,
        evidence: &mut ScenarioEvidence,
    ) -> Result<Self, String> {
        let release = world.root().join("release");
        let tools = world.root().join("tools");
        let temporary = world.root().join("tmp");
        for dir in [&release, &tools, &temporary] {
            fs::create_dir(dir).map_err(|error| error.to_string())?;
        }
        let cli = LatticeDriver::from_env().map_err(|error| error.to_string())?;
        let daemon = LatticeDaemonDriver::from_env().map_err(|error| error.to_string())?;
        fs::copy(cli.binary_path(), release.join("lattice")).map_err(|e| e.to_string())?;
        fs::copy(daemon.binary_path(), release.join("lattice-daemon"))
            .map_err(|e| e.to_string())?;
        fs::copy(
            daemon.binary_path().with_file_name("lattice-act"),
            release.join("lattice-act"),
        )
        .map_err(|e| format!("复制 lattice-act 失败：{e}"))?;
        // 带调试信息的三个二进制合计数百 MB，夹具用最快的压缩级别，避免打包超出单步时限。
        let mut pack = world.command("/bin/sh");
        pack.current_dir(&release).args([
            "-c",
            "archive=$1; shift; tar -cf - \"$@\" | gzip -1 > \"$archive\" && sha256sum \"$@\" \"$archive\" > SHA256SUMS",
            "fixture",
            ARCHIVE,
        ]).args(BINARIES);
        assert_exit_code(&run(pack, world, spec, evidence)?, 0).map_err(|e| e.to_string())?;

        executable(&tools.join("curl"), FAKE_CURL);
        executable(&tools.join("systemctl"), FAKE_SYSTEMCTL);
        world.set_env("PATH", format!("{}:/usr/bin:/bin", tools.display()));
        world.set_env("FIXTURE_ROOT", world.root().display().to_string());
        world.set_env("TMPDIR", temporary.display().to_string());
        Ok(Self {
            script: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh"),
            bin: world.home().join(".local/bin"),
            temporary,
        })
    }

    fn install(
        &self,
        world: &ScenarioWorld,
        spec: &ScenarioSpec,
        evidence: &mut ScenarioEvidence,
    ) -> Result<CommandOutcome, String> {
        // 与 curl | sh 一样从标准输入读取完整脚本。
        let mut command = world.command("/bin/sh");
        command.args(["-c", "exec /bin/sh < \"$1\"", "installer"]);
        command.arg(&self.script);
        let outcome = RunningCommand::spawn(command)
            .map_err(|e| e.to_string())?
            .wait(Some(world.budget(spec).cap_timeout(spec.step_timeout())))
            .map_err(|e| e.to_string())?;
        evidence.record_command("从标准输入运行 install.sh", &outcome);
        Ok(outcome)
    }

    fn assert_clean(&self, bin: &Path) -> Result<(), String> {
        if fs::read_dir(&self.temporary)
            .map_err(|e| e.to_string())?
            .next()
            .is_some()
        {
            return Err("下载临时目录没有清理".into());
        }
        if bin.is_dir() {
            for entry in fs::read_dir(bin).map_err(|e| e.to_string())? {
                if entry
                    .map_err(|e| e.to_string())?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".lattice-install.")
                {
                    return Err("安装暂存目录没有清理".into());
                }
            }
        }
        Ok(())
    }
}

#[test]
fn fast_install_script_installs_and_upgrades_all_binaries() {
    let spec = ScenarioSpec::fast("install-script-upgrade");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景失败");
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();
    let result = (|| -> Result<(), String> {
        let rig = InstallRig::new(&world, &spec, &mut evidence)?;
        executable(
            &world.root().join("tools/lattice"),
            "#!/bin/sh\nprintf '调用了 PATH 中的旧前端\\n' >&2\nexit 99\n",
        );
        world.start_daemon().map_err(|e| e.to_string())?;
        let outcome = rig.install(&world, &spec, &mut evidence)?;
        assert_exit_code(&outcome, 0).map_err(|e| e.to_string())?;
        let stdout = String::from_utf8_lossy(&outcome.stdout);
        if !stdout.contains("PATH 首位")
            || !stdout.contains(&world.root().join("tools/lattice").display().to_string())
        {
            return Err("安装成功后应指出 PATH 中仍遮蔽新版本的旧前端".into());
        }
        let old_inodes = BINARIES.map(|name| fs::metadata(rig.bin.join(name)).unwrap().ino());
        assert_exit_code(&rig.install(&world, &spec, &mut evidence)?, 0)
            .map_err(|e| e.to_string())?;
        for (name, old_inode) in BINARIES.into_iter().zip(old_inodes) {
            let metadata = fs::metadata(rig.bin.join(name)).unwrap();
            if old_inode == metadata.ino() {
                return Err(format!("升级必须替换 {name}，不能截断仍可能运行的二进制"));
            }
            if fs::read(rig.bin.join(name)).unwrap()
                != fs::read(world.root().join("release").join(name)).unwrap()
            {
                return Err(format!("安装的 {name} 与发布产物不同"));
            }
            if metadata.permissions().mode() & 0o777 != 0o755 {
                return Err(format!("{name} 的权限不是 0755"));
            }
        }
        let unit = fs::read_to_string(world.home().join(".config/systemd/user/lattice.service"))
            .map_err(|e| e.to_string())?;
        if !unit.contains(&format!(
            "ExecStart={} --state-root",
            rig.bin.join("lattice-daemon").display()
        )) {
            return Err("服务没有指向最终安装目录".into());
        }
        let calls = fs::read_to_string(world.root().join("systemctl.log")).unwrap();
        if calls.matches("--user restart lattice.service\n").count() != 2 {
            return Err("首次安装和升级都应经 daemon install 重启服务".into());
        }
        rig.assert_clean(&rig.bin)?;

        let custom = world.home().join("custom bin");
        world.set_env("LATTICE_INSTALL_DIR", custom.display().to_string());
        world.set_env("RELOAD_EXIT", "1");
        let outcome = rig.install(&world, &spec, &mut evidence)?;
        assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&outcome, "daemon-reload").map_err(|e| e.to_string())?;
        if String::from_utf8_lossy(&outcome.stdout).contains("安装完成")
            || BINARIES.iter().any(|name| !custom.join(name).is_file())
        {
            return Err("服务失败应保留已安装二进制，并以失败报告结果".into());
        }
        rig.assert_clean(&custom)?;
        world
            .stop_daemon()
            .map_err(|e| format!("停止夹具后台失败：{e:?}"))?;
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_install_script_rejects_failed_downloads_without_replacing_installation() {
    let spec = ScenarioSpec::fast("install-script-failures");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景失败");
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();
    let result = (|| -> Result<(), String> {
        let rig = InstallRig::new(&world, &spec, &mut evidence)?;
        fs::create_dir_all(&rig.bin).unwrap();
        for name in BINARIES {
            fs::write(rig.bin.join(name), format!("原有 {name}")).unwrap();
        }
        for (mode, message) in [("failed", "下载"), ("corrupt", "校验"), ("missing", "校验")]
        {
            world.set_env("DOWNLOAD_MODE", mode);
            let outcome = rig.install(&world, &spec, &mut evidence)?;
            assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
            assert_stderr_contains(&outcome, message).map_err(|e| e.to_string())?;
            for name in BINARIES {
                if fs::read_to_string(rig.bin.join(name)).unwrap() != format!("原有 {name}") {
                    return Err(format!("{mode} 失败后改写了 {name}"));
                }
            }
            if world
                .home()
                .join(".config/systemd/user/lattice.service")
                .exists()
            {
                return Err("下载或校验失败后不应创建服务".into());
            }
            rig.assert_clean(&rig.bin)?;
        }
        world.unset_env("DOWNLOAD_MODE");
        world.set_env("MANAGER_EXIT", "1");
        fs::remove_file(world.root().join("download.log")).unwrap();
        let outcome = rig.install(&world, &spec, &mut evidence)?;
        assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&outcome, "systemd").map_err(|e| e.to_string())?;
        if world.root().join("download.log").exists() {
            return Err("缺少用户级 systemd 时应在下载前失败".into());
        }
        world.unset_env("MANAGER_EXIT");
        executable(
            &world.root().join("tools/uname"),
            "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; -m) echo aarch64 ;; *) exit 99 ;; esac\n",
        );
        let outcome = rig.install(&world, &spec, &mut evidence)?;
        assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&outcome, "x86_64").map_err(|e| e.to_string())?;
        if world.root().join("download.log").exists() {
            return Err("未提供产物的架构不应开始下载".into());
        }
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}

#[test]
fn fast_install_script_restores_all_binaries_if_replacement_is_interrupted() {
    let spec = ScenarioSpec::fast("install-script-restore");
    let world = ScenarioWorld::new(&spec.name).expect("创建场景失败");
    let mut evidence = ScenarioEvidence::new(&world, &spec.name, Vec::<String>::new()).unwrap();
    let result = (|| -> Result<(), String> {
        let rig = InstallRig::new(&world, &spec, &mut evidence)?;
        fs::create_dir_all(&rig.bin).unwrap();
        for name in BINARIES {
            fs::write(rig.bin.join(name), format!("原有 {name}")).unwrap();
        }
        executable(
            &world.root().join("tools/mv"),
            r#"#!/bin/sh
set -eu
case "$3" in
    */.lattice-install.*/lattice)
        if [ "$REPLACE_MODE" = signal ]; then
            kill -TERM "$PPID"
        fi
        printf '模拟最后一次替换失败\n' >&2
        exit 1 ;;
esac
exec /usr/bin/mv "$@"
"#,
        );
        for (mode, expected_exit) in [("failed", 1), ("signal", 143)] {
            world.set_env("REPLACE_MODE", mode);
            let outcome = rig.install(&world, &spec, &mut evidence)?;
            assert_exit_code(&outcome, expected_exit).map_err(|e| e.to_string())?;
            for name in BINARIES {
                if fs::read_to_string(rig.bin.join(name)).unwrap() != format!("原有 {name}") {
                    return Err(format!("{mode} 后未恢复原有 {name}"));
                }
            }
            rig.assert_clean(&rig.bin)?;
        }
        fs::remove_file(world.root().join("tools/mv")).unwrap();
        // 模拟动态加载器无法执行新产物，仍经真实安装步骤进入暂存目录。
        executable(
            &world.root().join("tools/install"),
            r#"#!/bin/sh
set -eu
/usr/bin/install "$@"
for destination do :; done
printf '#!/bin/sh\nexit 127\n' > "$destination/lattice-act"
"#,
        );
        let outcome = rig.install(&world, &spec, &mut evidence)?;
        assert_exit_code(&outcome, 1).map_err(|e| e.to_string())?;
        assert_stderr_contains(&outcome, "无法运行").map_err(|e| e.to_string())?;
        for name in BINARIES {
            if fs::read_to_string(rig.bin.join(name)).unwrap() != format!("原有 {name}") {
                return Err(format!("运行预检失败后改写了 {name}"));
            }
        }
        if world
            .home()
            .join(".config/systemd/user/lattice.service")
            .exists()
        {
            return Err("文件替换或预检失败后不应配置服务".into());
        }
        rig.assert_clean(&rig.bin)?;
        Ok(())
    })();
    evidence.finish_report(result.err()).unwrap();
}
