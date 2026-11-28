---
status: active
---

# 安装 nightly 二进制

| 项 | 内容 |
| --- | --- |
| 目标 | 根目录 `install.sh` 下载并校验 nightly，安装同包的两个二进制，再经最终安装路径调用 `lattice daemon install`；安装与升级的用户入口见 [README](../../../../README.md#从-nightly-安装) |
| 前提 | 用 `LATTICE_BIN`、`LATTICE_DAEMON_BIN` 指定的真实二进制生成 tar.gz 与 SHA-256 清单；隔离 HOME/XDG、下载目录与安装目录，假 `curl` 只交付场景产物，假 `systemctl` 只记录调用；成功场景预先启动同批真实后台供 CLI 核验协议，不验证真实 systemd 启动、重启与通知机制，相关人工验证见[后台与升级](../manual/daemon-and-upgrade.md) |
| 相关测试 | `fast_install_script`：`fast_install_script_installs_and_upgrades_both_binaries`、`fast_install_script_rejects_failed_downloads_without_replacing_installation`、`fast_install_script_restores_both_binaries_if_replacement_is_interrupted` |

## 操作

1. 从标准输入运行完整安装脚本，首次安装到默认目录后重复运行；PATH 中放置会报错的旧前端，确认服务配置使用本次安装的前端。
2. 通过 `LATTICE_INSTALL_DIR` 指定含空格的目录，让 `systemctl daemon-reload` 失败。
3. 准备原有安装，分别模拟下载失败、压缩包损坏、清单缺失压缩包条目，再模拟 systemd 用户管理器不可用与未提供产物的架构。
4. 第一个二进制替换后，让第二次重命名失败或向安装脚本发送 TERM；另模拟暂存二进制无法执行。

## 断言

- 首次安装与重复升级均退出 `0`；两个文件内容与发布产物一致、权限为 `0755`，升级更换文件 inode；unit 指向最终安装路径，首次安装与升级均调用服务重启。
- PATH 中旧前端没有被执行，成功输出提示应把安装目录放在 PATH 首位，并指出当前旧入口。
- 服务配置失败时向外返回非零退出码与 CLI 的原始诊断，保留已安装的二进制，不输出安装完成。
- 下载、校验失败时旧文件保持不变，不写服务单元；systemd 用户管理器不可用与架构不匹配时在下载前失败。
- 第二次替换失败或中断时恢复两个原文件；暂存二进制无法运行时保持原安装，这些失败均不配置服务。
- 上述场景结束后清理下载和安装暂存目录。
