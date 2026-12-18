#!/bin/sh
# Copyright 2026 Ast Rin
# SPDX-License-Identifier: Apache-2.0

fail() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

restore_installation() {
    restore_failed=0
    for binary in lattice lattice-daemon lattice-act; do
        # 暂存源消失表示 rename 已完成；无需依赖可能被信号打断的标记更新。
        if [ -f "$staging_dir/$binary" ]; then
            continue
        fi
        if [ -e "$staging_dir/previous-$binary" ] || [ -L "$staging_dir/previous-$binary" ]; then
            mv -fT -- "$staging_dir/previous-$binary" "$install_dir/$binary" \
                || restore_failed=1
        else
            rm -f -- "$install_dir/$binary" || restore_failed=1
        fi
    done
    [ "$restore_failed" -eq 0 ]
}

cleanup() {
    if [ "$replace_pending" -eq 1 ] && ! restore_installation; then
        printf '错误：无法完整恢复原安装，备份保留在 %s。\n' "$staging_dir" >&2
    elif [ -n "$staging_dir" ]; then
        rm -rf -- "$staging_dir"
    fi
    if [ -n "$download_dir" ]; then
        rm -rf -- "$download_dir"
    fi
}

verify_checksum() {
    # 清单包含多个文件；必须找到当前文件，不能用 --ignore-missing 跳过它。
    awk -v name="$1" '$2 == name { print; count++ } END { if (count != 1) exit 1 }' \
        "$download_dir/SHA256SUMS" > "$download_dir/check.sha256" \
        || fail "校验清单必须恰好包含一条 $1 的 SHA-256。"
    (cd "$download_dir" && sha256sum --check --strict --status check.sha256) \
        || fail "$1 的 SHA-256 校验失败，请重新运行安装脚本。"
}

main() {
    set -eu

    case "${1:-}" in
        -h|--help)
            cat <<'EOF'
安装或升级 LATTICE nightly，并安装、重启当前用户的后台服务

用法：sh install.sh

环境变量：
  LATTICE_INSTALL_DIR  二进制安装目录，须为绝对路径；默认 $HOME/.local/bin

要求：x86_64 Linux、glibc 2.39 或更新版本、可用的 systemd 用户服务
EOF
            return
            ;;
    esac
    [ "$#" -eq 0 ] || fail "不支持安装参数；查看用法请运行 sh install.sh --help。"

    for tool in uname curl tar gzip sha256sum awk mktemp install ln mv mkdir rm systemctl; do
        command -v "$tool" >/dev/null 2>&1 || fail "缺少命令 $tool，请安装后重试。"
    done
    [ "$(uname -s)" = Linux ] || fail "LATTICE 仅支持 Linux。"
    [ "$(uname -m)" = x86_64 ] || fail "nightly 目前只提供 x86_64 Linux 二进制。"

    if [ -n "${LATTICE_INSTALL_DIR:-}" ]; then
        install_dir=$LATTICE_INSTALL_DIR
    else
        [ -n "${HOME:-}" ] || fail "请设置 HOME 或 LATTICE_INSTALL_DIR。"
        install_dir=$HOME/.local/bin
    fi
    case "$install_dir" in
        /*) ;;
        *) fail "安装目录必须是绝对路径：$install_dir" ;;
    esac
    systemctl --user show-environment >/dev/null \
        || fail "无法连接 systemd 用户服务，请在可用的用户登录会话中重试。"

    download_dir=
    staging_dir=
    replace_pending=0
    trap cleanup 0
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    download_dir=$(mktemp -d "${TMPDIR:-/tmp}/lattice-download.XXXXXX")

    base=https://github.com/Skyline10124/lattice/releases/download/nightly
    archive=lattice-nightly-x86_64-unknown-linux-gnu.tar.gz
    printf '正在下载 LATTICE nightly…\n'
    for file in "$archive" SHA256SUMS; do
        curl --fail --location --silent --show-error --proto '=https' --tlsv1.2 \
            --retry 3 --connect-timeout 15 --max-time 300 \
            --output "$download_dir/$file" "$base/$file" \
            || fail "下载 $file 失败，请检查网络后重试。"
    done
    verify_checksum "$archive"
    tar -xzf "$download_dir/$archive" -C "$download_dir" lattice lattice-daemon lattice-act \
        || fail "无法解压 nightly 安装包。"
    for binary in lattice lattice-daemon lattice-act; do
        [ -f "$download_dir/$binary" ] && [ ! -L "$download_dir/$binary" ] \
            || fail "安装包中的 $binary 必须是普通文件。"
        verify_checksum "$binary"
    done

    mkdir -p -- "$install_dir"
    install_dir=$(CDPATH= cd -- "$install_dir" && pwd -P)
    for binary in lattice lattice-daemon lattice-act; do
        [ ! -d "$install_dir/$binary" ] || fail "安装目标是目录：$install_dir/$binary"
    done
    # 暂存文件与目标位于同一文件系统；重命名不截断仍被旧进程使用的可执行文件。
    staging_dir=$(mktemp -d "$install_dir/.lattice-install.XXXXXX")
    install -m 755 -- "$download_dir/lattice" "$download_dir/lattice-daemon" "$download_dir/lattice-act" "$staging_dir/"
    for binary in lattice lattice-daemon lattice-act; do
        case "$binary" in
            lattice-act) probe=--build-id ;;
            *) probe=--help ;;
        esac
        "$staging_dir/$binary" "$probe" >/dev/null \
            || fail "$binary 无法运行；nightly 要求 glibc 2.39 或更新版本。"
    done
    for binary in lattice lattice-daemon lattice-act; do
        if [ -e "$install_dir/$binary" ] || [ -L "$install_dir/$binary" ]; then
            ln -P -- "$install_dir/$binary" "$staging_dir/previous-$binary"
        fi
    done
    replace_pending=1
    for binary in lattice-act lattice-daemon lattice; do
        mv -fT -- "$staging_dir/$binary" "$install_dir/$binary"
    done
    replace_pending=0

    # 服务单元、重启和协议核验统一由 CLI 负责；保留它的诊断与退出码。
    "$install_dir/lattice" daemon install

    printf '安装完成：%s\n' "$install_dir"
    current_lattice=$(command -v lattice || true)
    if [ "$current_lattice" != "$install_dir/lattice" ]; then
        printf '请将 %s 放在 PATH 首位，然后运行 lattice daemon status。\n' "$install_dir"
        if [ -n "$current_lattice" ]; then
            printf '当前 PATH 中的 lattice 指向：%s\n' "$current_lattice"
        fi
    fi
}

# 先读完函数定义再执行，适用于 curl 下载后通过管道交给 sh 的入口。
main "$@"
