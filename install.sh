#!/bin/sh
# Linux 一键配置脚本 —— 安装脚本
#
# 用法:
#   curl -fsSL https://raw.githubusercontent.com/vansour/linux/main/install.sh | sudo sh
#   sudo sh install.sh                  # 安装最新版本
#   sudo sh install.sh v0.0.1           # 安装指定版本
#   sudo PREFIX=/opt sh install.sh      # 自定义安装目录（默认 /usr/local/bin）
#
# 只做三件事：下载、校验 sha256、安装。不修改系统配置。

set -eu

REPO="vansour/linux"
BIN_NAME="linux"
PREFIX="${PREFIX:-/usr/local/bin}"
ASSET_ARCH="x86_64-unknown-linux-gnu"

die() {
    printf '\033[1;31m[✗]\033[0m %s\n' "$*" >&2
    exit 1
}

info() {
    printf '\033[1;36m[i]\033[0m %s\n' "$*"
}

ok() {
    printf '\033[1;32m[✓]\033[0m %s\n' "$*"
}

warn() {
    printf '\033[1;33m[!]\033[0m %s\n' "$*" >&2
}

# ---- 环境检查 ----
if [ "$(id -u)" -ne 0 ]; then
    die "需要 root 权限，请用 sudo 运行。"
fi

if [ "$(uname -s)" != "Linux" ]; then
    die "仅支持 Linux，当前系统是 $(uname -s)。"
fi

if [ "$(uname -m)" != "x86_64" ]; then
    die "当前只发布 x86_64 产物，当前架构是 $(uname -m)。"
fi

if [ ! -r /etc/os-release ]; then
    die "读不到 /etc/os-release，无法确认系统版本。"
fi

# shellcheck disable=SC1091
. /etc/os-release
if [ "${ID:-}" != "debian" ] || [ "${VERSION_ID:-}" != "13" ]; then
    die "本工具仅支持 Debian 13 (trixie)，当前系统是 ${PRETTY_NAME:-未知}。"
fi

for cmd in curl tar sha256sum install; do
    command -v "$cmd" >/dev/null 2>&1 || die "缺少命令: $cmd"
done

# ---- 解析版本 ----
# 用 releases/latest 的重定向地址取标签，不查 API：GitHub 对未认证的
# api.github.com 请求按 IP 限制 60 次/小时，共享出口的机器很容易撞上 403。
# -I 只取响应头，最终地址形如 .../releases/tag/v0.0.1。
TAG="${1:-}"
if [ -z "$TAG" ]; then
    info "正在查询最新版本 ..."
    final_url="$(curl -fsSIL --connect-timeout 15 --max-time 60 -o /dev/null \
        -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null)" \
        || die "无法访问 GitHub，请检查网络。"
    case "$final_url" in
        */releases/tag/*)
            TAG="${final_url##*/releases/tag/}"
            TAG="${TAG%%[?#]*}"
            ;;
        *)
            die "仓库尚未发布任何版本，或 GitHub 返回了异常页面。
可手动指定版本: sudo sh install.sh v0.0.1"
            ;;
    esac
fi

case "$TAG" in
    v*) ;;
    *) TAG="v${TAG}" ;;
esac

VER="${TAG#v}"
ASSET="${BIN_NAME}-${VER}-${ASSET_ARCH}"
BASE="https://github.com/${REPO}/releases/download/${TAG}"

info "版本: ${TAG}"

TMP="$(mktemp -d)"
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

info "下载 ${ASSET} ..."
curl -fsSL --connect-timeout 15 --max-time 300 -o "${TMP}/${ASSET}" "${BASE}/${ASSET}" \
    || die "下载失败: ${BASE}/${ASSET}"

info "下载校验文件 ..."
curl -fsSL --connect-timeout 15 --max-time 60 -o "${TMP}/${ASSET}.sha256" "${BASE}/${ASSET}.sha256" \
    || die "校验文件下载失败，出于安全考虑中止。"

# 校验文件里同时含 tar.gz 的记录，只比对本次下载的二进制
expected="$(awk -v f="${ASSET}" '$2 == f { print $1 }' "${TMP}/${ASSET}.sha256")"
[ -n "$expected" ] || die "校验文件中没有 ${ASSET} 的记录。"

actual="$(sha256sum "${TMP}/${ASSET}" | awk '{ print $1 }')"
[ "$expected" = "$actual" ] || die "sha256 校验失败，文件可能不完整或被篡改。"
ok "sha256 校验通过"

install -d -m 0755 "$PREFIX"
install -m 0755 "${TMP}/${ASSET}" "${PREFIX}/${BIN_NAME}"
ok "已安装到 ${PREFIX}/${BIN_NAME}"

"${PREFIX}/${BIN_NAME}" --version

printf '\n'
info "运行方式: sudo ${PREFIX}/${BIN_NAME}"
case ":${PATH}:" in
    *":${PREFIX}:"*) ;;
    *) warn "${PREFIX} 不在 PATH 中，可用完整路径调用，或把它加入 PATH。" ;;
esac
