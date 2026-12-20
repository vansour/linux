#!/usr/bin/env bash
# ============================================================
# 模块: systemd-resolved
# id: resolved
#
# 把系统切换到 systemd-resolved 做 DNS 解析。
#
# 三件事：
#   1. 让 resolved 接管 /etc/resolv.conf（改成指向它维护的 stub 的符号链接）
#   2. 识别并卸载会抢 53 端口的本地解析器（dnsmasq / unbound / named /
#      pdns-recursor / coredns / stubby / dnscrypt-proxy）
#   3. 上游 DNS 默认固定为 Cloudflare + Google（明文），也可在启用时
#      从前置列表里换一家；只走明文，不启用 DoT
#
# 安全模型与 07-networkd 一致：快照 → 看门狗 → 验证 → 卸载 → 复验 → 确认。
# 但 DNS 的失败模式不同：网络还在、解析没了，症状是「能 ping IP 不能开网页」，
# 比断网更难察觉，所以每一步都必须用真实查询验证，不能只看服务状态。
# ============================================================

RESOLVED_CONF_FILE="${RESOLVED_CONF_FILE:-/etc/systemd/resolved.conf}"
RESOLVED_DROPIN_DIR="${RESOLVED_DROPIN_DIR:-/etc/systemd/resolved.conf.d}"
RESOLVED_OUR_DROPIN="${RESOLVED_OUR_DROPIN:-$RESOLVED_DROPIN_DIR/99-vansour.conf}"
RESOLVED_STUB="${RESOLVED_STUB:-/run/systemd/resolve/stub-resolv.conf}"
RESOLVED_STATE_DIR="${RESOLVED_STATE_DIR:-/run/vansour-resolved}"
RESOLVED_WATCHDOG_UNIT="${RESOLVED_WATCHDOG_UNIT:-vansour-resolved-rollback}"
RESOLVED_WATCHDOG_DELAY="${RESOLVED_WATCHDOG_DELAY:-120}"
RESOLVED_PROBE_NAME="${RESOLVED_PROBE_NAME:-example.com}"
RESOLV_CONF="${RESOLV_CONF:-/etc/resolv.conf}"

# ------------------------------------------------------------
# 可选上游（明文，主 + 备用）
#
# 每一项各配一个同厂备用地址：只写一个 nameserver 等于单点故障，
# 主地址挂了整体就不可用。默认用第 0 项（Cloudflare + Google）。
#
# 只保留明文 —— DoT 需要 853 端口与证书主机名校验，是另一套流程，
# 本模块不提供。
# ------------------------------------------------------------
RESOLVED_DNS_NAMES=(
    "Cloudflare + Google"
    "Cloudflare"
    "Google"
    "DNSPod 腾讯"
    "AliDNS 阿里"
)
RESOLVED_DNS_V4_SETS=(
    "1.1.1.1 1.0.0.1 8.8.8.8 8.8.4.4"
    "1.1.1.1 1.0.0.1"
    "8.8.8.8 8.8.4.4"
    "119.29.29.29 119.28.28.28"
    "223.5.5.5 223.6.6.6"
)
RESOLVED_DNS_V6_SETS=(
    "2606:4700:4700::1111 2606:4700:4700::1001 2001:4860:4860::8888 2001:4860:4860::8844"
    "2606:4700:4700::1111 2606:4700:4700::1001"
    "2001:4860:4860::8888 2001:4860:4860::8844"
    ""
    ""
)
RESOLVED_DNS_NOTES=(
    "境外 · 默认"
    "境外 · 隐私优先"
    "境外 · 老牌稳定"
    "境内 · 腾讯"
    "境内 · 阿里"
)

# 选定的上游下标。启用流程开头会让用户选，默认 0。
RESOLVED_DNS_CHOICE=0

# 会与 resolved 抢 53 端口的解析器。单元名 -> 各发行版的包名。
RESOLVED_CONFLICT_UNITS=(dnsmasq unbound named pdns-recursor coredns stubby dnscrypt-proxy)
RESOLVED_CONFLICT_PKGS_DEB=(
    dnsmasq dnsmasq-base unbound unbound-anchor bind9 bind9-daemon
    pdns-recursor stubby dnscrypt-proxy
)
RESOLVED_CONFLICT_PKGS_RHEL=(
    dnsmasq unbound bind bind-utils pdns-recursor stubby dnscrypt-proxy
)

# 卸载预览里出现这些就整体中止 —— 它们与 DNS 无关，丢了会伤系统。
RESOLVED_PURGE_FORBIDDEN=(systemd openssh-server linux-image grub initramfs-tools)

# ============================================================
# 探测
# ============================================================
_resolved_installed() {
    _resolved_unit_installed systemd-resolved && have_cmd resolvectl
}

_resolved_unit_installed() {
    local u="$1" d
    for d in /etc/systemd/system /run/systemd/system \
             /usr/lib/systemd/system /lib/systemd/system; do
        [[ -f "$d/$u.service" ]] && return 0
    done
    return 1
}

# 只查服务状态，绝不调用 resolvectl / systemctl show-timesync 这类
# 会经 D-Bus 激活服务的命令 —— 一个只读的状态行把用户手动停掉的服务
# 拉起来，是最容易让人摸不着头脑的行为（实测 resolvectl status 必拉起）。
_resolved_active() {
    have_cmd systemctl || return 1
    systemctl is-active --quiet systemd-resolved 2>/dev/null
}

_resolved_have_systemd() {
    [[ -d /run/systemd/system ]] && have_cmd systemctl
}

# /etc/resolv.conf 现在是什么形态
#   stub    → 指向 stub-resolv.conf（resolved 最推荐的模式）
#   uplink  → 指向 resolv.conf（直连上游，不经过 53 桩）
#   static  → 指向 /usr/lib/systemd/resolv.conf（只有桩地址，没有 search）
#   other   → 普通的静态文件，或指向别处（被别的包管理）
_resolved_resolv_mode() {
    local r="${RESOLV_CONF:-/etc/resolv.conf}"
    if [[ -L "$r" ]]; then
        case "$(readlink -f "$r" 2>/dev/null)" in
            */systemd/resolve/stub-resolv.conf) printf 'stub'; return ;;
            */systemd/resolve/resolv.conf)      printf 'uplink'; return ;;
            */systemd/resolv.conf)              printf 'static'; return ;;
        esac
        printf 'other'
        return
    fi
    if [[ -f "$r" ]]; then
        # 普通文件里如果只有 127.0.0.53，其实也是在走 stub，只是写法老
        local ns
        ns="$(awk '/^[[:space:]]*nameserver[[:space:]]+/ { print $2 }' "$r" 2>/dev/null)"
        if [[ "$ns" == "127.0.0.53" ]]; then
            printf 'stub'
        else
            printf 'other'
        fi
        return
    fi
    printf 'missing'
}

_resolved_mode_label() {
    case "$1" in
        stub)    printf 'stub-resolv.conf（推荐，含 search 域）' ;;
        uplink)  printf 'resolv.conf（直连上游，绕过本地桩）' ;;
        static)  printf '/usr/lib/systemd/resolv.conf（仅桩地址）' ;;
        other)   printf '普通文件（由其它程序管理）' ;;
        missing) printf '不存在' ;;
        *)       printf '%s' "$1" ;;
    esac
}

# 53 端口上不是 resolved 自己的监听者。
# 用 ss 而不是 netstat：前者是 iproute2 的一部分，几乎必然存在。
_resolved_port53_holders() {
    have_cmd ss || return 0
    ss -Hlntup 'sport = :53' 2>/dev/null \
        | grep -v 'systemd-resolve' \
        | awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^users:/) { print $i; break } }' \
        | sed 's/users:(("//; s/".*//' \
        | sort -u
}

# 本机是否真的有可用的 IPv4 / IPv6。
# 判据是默认路由而不是「有没有地址」：只有 link-local 的 IPv6 地址
# 写进去也无法解析。
_resolved_has_ipv4() {
    ip -4 route show default 2>/dev/null | grep -q .
}

_resolved_has_ipv6() {
    ip -6 route show default 2>/dev/null | grep -q .
}

# 要写入的 DNS 列表（空格分隔）。只含明文地址，不含 DoT 的 #主机名。
_resolved_upstream_dns() {
    local i="${RESOLVED_DNS_CHOICE:-0}" out=()
    ((${#RESOLVED_DNS_V4_SETS[@]})) || return 0
    ((i >= 0 && i < ${#RESOLVED_DNS_V4_SETS[@]})) || i=0

    local -a v4 v6
    read -ra v4 <<<"${RESOLVED_DNS_V4_SETS[i]}"
    read -ra v6 <<<"${RESOLVED_DNS_V6_SETS[i]}"
    _resolved_has_ipv4 && out+=("${v4[@]}")
    _resolved_has_ipv6 && out+=("${v6[@]}")
    # 两个协议栈都没有默认路由时退回 IPv4 那组：配置总得写点东西，
    # 而且这种机器本来就上不了网，写什么都不会更糟。
    ((${#out[@]})) || out=("${v4[@]}")
    printf '%s\n' "${out[@]}"
}

# 解析是否真的能用。用 getent 走系统 NSS 链路，等价于普通程序的行为。
# 只查一次不够：resolved 刚重启时它自己的上游连接尚未建立。
_resolved_probe_system() {
    getent hosts "$RESOLVED_PROBE_NAME" >/dev/null 2>&1
}

# 直接问指定 DNS 服务器能否解析。
#   0 = 可用   1 = 不可用   2 = 系统上没有查询工具，无法判断
#
# nslookup 有 bind / busybox 等多个实现，退出码语义不完全一致，而失败
# 信息（timed out / SERVFAIL 等）一定会出现在输出里。以输出为准更稳。
_resolved_probe_server() {
    local server="$1" out rc

    if have_cmd dig; then
        out="$(dig +short +time=3 +tries=1 "@$server" "$RESOLVED_PROBE_NAME" A 2>&1)" && rc=0 || rc=$?
        ((rc == 0)) && [[ -n "$out" ]] && return 0
        return 1
    fi

    if have_cmd host; then
        out="$(host -W 3 "$RESOLVED_PROBE_NAME" "$server" 2>&1)" && rc=0 || rc=$?
        ((rc == 0)) && printf '%s' "$out" | grep -q 'has address' && return 0
        return 1
    fi

    local is_busybox=0
    if have_cmd nslookup; then
        out="$(nslookup "$RESOLVED_PROBE_NAME" "$server" 2>&1)"
    elif have_cmd busybox; then
        is_busybox=1
        out="$(busybox nslookup "$RESOLVED_PROBE_NAME" "$server" 2>&1)"
    else
        return 2
    fi

    if printf '%s' "$out" | grep -qiE 'timed out|no servers could be reached|SERVFAIL|REFUSED|NXDOMAIN|can.t find'; then
        return 1
    fi
    if ((is_busybox)); then
        printf '%s' "$out" | grep -q 'Name:' && return 0
    else
        printf '%s' "$out" | grep -q 'Non-authoritative answer' && return 0
    fi
    return 1
}

# nsswitch.conf 里 resolve 模块的位置。不在 hosts 行里的话，
# 即使 resolved 在跑，glibc 也不会用它（只有 resolvectl 这类走 D-Bus 的会）。
_resolved_nss_ok() {
    local line
    line="$(awk '$1 == "hosts:" { print; exit }' /etc/nsswitch.conf 2>/dev/null)"
    [[ -n "$line" ]] || return 1
    [[ "$line" == *resolve* ]]
}

# ============================================================
# 冲突探测
# ============================================================
_resolved_conflict_units() {
    local u
    for u in "${RESOLVED_CONFLICT_UNITS[@]}"; do
        _resolved_unit_installed "$u" && printf '%s\n' "$u"
    done
}

_resolved_pkg_installed() {
    case "$DISTRO_FAMILY" in
        debian) dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'install ok installed' ;;
        rhel)   rpm -q "$1" >/dev/null 2>&1 ;;
        *)      return 1 ;;
    esac
}

_resolved_conflict_pkgs() {
    local list_name=""
    case "$DISTRO_FAMILY" in
        debian) list_name="RESOLVED_CONFLICT_PKGS_DEB" ;;
        rhel)   list_name="RESOLVED_CONFLICT_PKGS_RHEL" ;;
        *)      return 0 ;;
    esac
    local -n _rp="$list_name"
    local p
    for p in "${_rp[@]}"; do
        _resolved_pkg_installed "$p" && printf '%s\n' "$p"
    done
}

# 卸载模拟。输出每行一个包名，与 07-networkd 里的实现保持同一套解析。
_resolved_remove_simulate() {
    (($#)) || return 0
    case "$DISTRO_FAMILY" in
        debian)
            DEBIAN_FRONTEND=noninteractive apt-get remove -s -- "$@" 2>/dev/null \
                | awk '
                    /^The following packages will be REMOVED:/ { s = 1; next }
                    !s { next }
                    /^[0-9]+ upgraded/ || /^$/ { exit }
                    { for (i = 1; i <= NF; i++) print $i }
                '
            ;;
        rhel) printf '%s\n' "$@" ;;
        *)    printf '%s\n' "$@" ;;
    esac
}

# 卸载预览里出现关键包就拒绝。按包名精确比对，不做子串匹配。
_resolved_purge_guard() {
    local removal="$1" line bad tok
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        for tok in $line; do
            tok="${tok%%:*}"
            for bad in "${RESOLVED_PURGE_FORBIDDEN[@]}"; do
                if [[ "$tok" == "$bad" || "$tok" == "$bad"-* ]]; then
                    printf '%s' "$tok"
                    return 1
                fi
            done
        done
    done <<<"$removal"
    return 0
}

# ============================================================
# 现场快照 / 回滚
# ============================================================
_resolved_snapshot() {
    local dir="$RESOLVED_STATE_DIR"
    rm -rf "$dir"
    mkdir -p "$dir" || return 1

    # /etc/resolv.conf 按字节复制，符号链接按链接复制（cp -a 保留相对目标）
    local r="${RESOLV_CONF:-/etc/resolv.conf}"
    if [[ -e "$r" || -L "$r" ]]; then
        cp -a "$r" "$dir/resolv.conf" 2>/dev/null || return 1
        printf '1\n' >"$dir/resolv_existed"
    else
        printf '0\n' >"$dir/resolv_existed"
    fi

    # resolved 的服务启用状态与运行状态
    local state
    state="$(systemctl is-enabled systemd-resolved 2>/dev/null || true)"
    printf '%s\n' "${state:-disabled}" >"$dir/resolved_was_enabled"
    if _resolved_active; then
        printf '1\n' >"$dir/resolved_was_active"
    else
        printf '0\n' >"$dir/resolved_was_active"
    fi

    # 主配置与 drop-in 目录下的全部文件。启用时两者都会被删掉换成本
    # 工具的一份，回滚必须原样放回 —— 包括别的工具写的 drop-in。
    # 主配置与我们自己的目标文件必须无条件列入（即使还不存在）——
    # 回滚要负责把它们删掉，只记「当时存在的文件」会漏掉我们新建的那份。
    local -a victims=("$RESOLVED_CONF_FILE" "$RESOLVED_OUR_DROPIN")
    local f
    shopt -s nullglob
    for f in "$RESOLVED_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        [[ "$f" == "$RESOLVED_OUR_DROPIN" ]] && continue
        victims+=("$f")
    done
    shopt -u nullglob
    files_snapshot "$dir/conf" "${victims[@]}" || return 1

    # 冲突单元与软件包
    : >"$dir/units"
    local u
    for u in "${RESOLVED_CONFLICT_UNITS[@]}"; do
        state="$(systemctl is-enabled "$u.service" 2>/dev/null || true)"
        printf '%s %s\n' "$u" "${state:-not-found}" >>"$dir/units"
    done

    _resolved_snapshot_pkgs >"$dir/packages"
    return 0
}

# 要记的包 = 冲突包 + 模拟卸载会连带删掉的包，输出 pkg=version。
# 记版本是为了回滚时装回原样，而不是被升级到仓库当前版本。
_resolved_snapshot_pkgs() {
    local pkgs=() names=() p
    while IFS= read -r p; do
        [[ -n "$p" ]] && pkgs+=("$p")
    done < <(_resolved_conflict_pkgs)
    ((${#pkgs[@]})) || return 0

    while IFS= read -r p; do
        [[ -n "$p" ]] && names+=("$p")
    done < <(
        printf '%s\n' "${pkgs[@]}"
        _resolved_remove_simulate "${pkgs[@]}" \
            | grep -v '^$' \
            | grep -vxF -f <(printf '%s\n' "${pkgs[@]}")
    )

    local n
    for n in "${names[@]}"; do
        case "$DISTRO_FAMILY" in
            debian)
                p="$(dpkg-query -W -f='${Version}' "$n" 2>/dev/null)"
                [[ -n "$p" ]] && printf '%s=%s\n' "$n" "$p"
                ;;
            rhel)
                p="$(rpm -q --qf '%{VERSION}-%{RELEASE}' "$n" 2>/dev/null)"
                [[ -n "$p" && "$p" != *"not installed"* ]] && printf '%s=%s\n' "$n" "$p"
                ;;
        esac
    done
}

# 回滚。顺序很关键：先恢复 /etc/resolv.conf，系统立刻找回解析能力，
# 再慢慢处理服务与软件包 —— 解析恢复得越早，回滚过程中的可用性越好。
_resolved_rollback() {
    local dir="$RESOLVED_STATE_DIR"
    local r="${RESOLV_CONF:-/etc/resolv.conf}"

    if [[ ! -d "$dir" ]]; then
        log_warn "找不到现场快照 $dir，无法自动回滚。"
        return 1
    fi

    log_info "正在回滚到迁移前的状态..."

    # 1) resolv.conf 立即还原
    if [[ -e "$dir/resolv_existed" ]] && [[ "$(cat "$dir/resolv_existed")" == "1" ]]; then
        rm -f "$r"
        cp -a "$dir/resolv.conf" "$r" 2>/dev/null || true
    else
        rm -f "$r"
    fi

    # 2) 主配置与 drop-in 全部还原（原本没有的会被删掉）
    files_restore "$dir/conf"

    # 3) 重装软件包（在恢复单元状态之前，否则 start 找不到单元）
    local specs=() names=() spec
    while IFS= read -r spec; do
        [[ -n "$spec" ]] || continue
        specs+=("$spec")
        names+=("${spec%%=*}")
    done <"$dir/packages" 2>/dev/null
    if ((${#specs[@]})); then
        log_info "重新安装 ${#specs[@]} 个软件包..."
        case "$DISTRO_FAMILY" in
            debian)
                DEBIAN_FRONTEND=noninteractive apt-get install -y --allow-downgrades \
                    -- "${specs[@]}" >/dev/null 2>&1 \
                    || log_warn "重装软件包失败，请手动执行: apt-get install ${names[*]}"
                ;;
            rhel)
                dnf install -y -- "${names[@]}" >/dev/null 2>&1 \
                    || log_warn "重装软件包失败，请手动执行: dnf install ${names[*]}"
                ;;
        esac
    fi

    # 4) 恢复冲突单元状态。not-found 表示原本就没有，跳过。
    local u state
    while read -r u state; do
        [[ -n "$u" ]] || continue
        [[ "$state" == "not-found" ]] && continue
        systemctl unmask "$u.service" >/dev/null 2>&1 || true
        case "$state" in
            enabled)
                systemctl enable "$u.service" >/dev/null 2>&1 || true
                systemctl start "$u.service" >/dev/null 2>&1 || true
                ;;
            masked)  systemctl mask "$u.service" >/dev/null 2>&1 || true ;;
            *)       systemctl disable "$u.service" >/dev/null 2>&1 || true ;;
        esac
    done <"$dir/units" 2>/dev/null

    # 5) resolved 回到原来的启用/运行状态
    if [[ -f "$dir/resolved_was_enabled" ]]; then
        case "$(cat "$dir/resolved_was_enabled")" in
            enabled)  systemctl enable systemd-resolved >/dev/null 2>&1 || true ;;
            masked)   systemctl mask systemd-resolved >/dev/null 2>&1 || true ;;
            *)        systemctl disable systemd-resolved >/dev/null 2>&1 || true ;;
        esac
    fi
    if [[ -f "$dir/resolved_was_active" ]] && [[ "$(cat "$dir/resolved_was_active")" == "0" ]]; then
        systemctl stop systemd-resolved >/dev/null 2>&1 || true
    else
        systemctl restart systemd-resolved >/dev/null 2>&1 || true
    fi

    rm -rf "$dir"
    log_ok "回滚完成。"
    return 0
}

# ============================================================
# 看门狗（与 07-networkd 同一套做法）
# ============================================================
_resolved_watchdog_arm() {
    local script="$RESOLVED_STATE_DIR/rollback.sh"
    mkdir -p "$RESOLVED_STATE_DIR" || return 1

    {
        printf '#!/usr/bin/env bash\nset -uo pipefail\n'
        declare -f have_cmd log_info log_warn log_ok log_err log_debug \
                    _resolved_active _resolved_rollback \
                    files_restore _ts _log_write _log_rotate
        # 脚本带 set -u：每个被引用的变量都必须有确定的值，少一个就当场退出，
        # 保护等于没有。
        printf 'RESOLVED_STATE_DIR=%q\n' "$RESOLVED_STATE_DIR"
        printf 'RESOLV_CONF=%q\n' "${RESOLV_CONF:-/etc/resolv.conf}"
        printf 'RESOLVED_OUR_DROPIN=%q\n' "$RESOLVED_OUR_DROPIN"
        printf 'RESOLVED_DROPIN_DIR=%q\n' "$RESOLVED_DROPIN_DIR"
        printf 'RESOLVED_CONF_FILE=%q\n' "$RESOLVED_CONF_FILE"
        printf 'DISTRO_FAMILY=%q\n' "${DISTRO_FAMILY:-unknown}"
        printf 'C_RESET=%q C_GREEN=%q C_YELLOW=%q C_BRED=%q C_CYAN=%q C_DIM=%q\n' \
            "${C_RESET:-}" "${C_GREEN:-}" "${C_YELLOW:-}" "${C_BRED:-}" "${C_CYAN:-}" "${C_DIM:-}"
        printf 'LOG_LEVEL=%q LOG_MAX_BYTES=%q LOG_FILE=%q\n' \
            "${LOG_LEVEL:-info}" "${LOG_MAX_BYTES:-1048576}" "${LOG_FILE:-/var/log/linux-toolkit.log}"
        printf '\n'
        printf 'if [[ -e %q ]]; then\n' "$RESOLVED_STATE_DIR/confirmed"
        printf '  echo "已确认解析正常，跳过回滚"\n'
        printf 'else\n'
        printf '  echo "未在时限内确认，开始自动回滚"\n'
        printf '  _resolved_rollback\n'
        printf 'fi\n'
        printf 'rm -rf %q\n' "$RESOLVED_STATE_DIR"
    } >"$script" || return 1
    chmod +x "$script" || return 1

    have_cmd systemctl || return 1
    systemctl reset-failed "$RESOLVED_WATCHDOG_UNIT.timer" "$RESOLVED_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    systemd-run --unit="$RESOLVED_WATCHDOG_UNIT" --on-active="$RESOLVED_WATCHDOG_DELAY" \
        --description="resolved 迁移看门狗（超时自动回滚）" \
        /bin/bash "$script" >/dev/null 2>&1 || {
        log_err "无法启动看门狗（systemd-run 失败）。"
        return 1
    }
    log_ok "看门狗已启动：${RESOLVED_WATCHDOG_DELAY} 秒内未确认则自动回滚。"
    return 0
}

_resolved_watchdog_confirm() {
    mkdir -p "$RESOLVED_STATE_DIR" && : >"$RESOLVED_STATE_DIR/confirmed" || return 1
    systemctl stop "$RESOLVED_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$RESOLVED_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$RESOLVED_WATCHDOG_UNIT.timer" "$RESOLVED_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    return 0
}

_resolved_watchdog_cleanup() {
    systemctl stop "$RESOLVED_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$RESOLVED_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$RESOLVED_WATCHDOG_UNIT.timer" "$RESOLVED_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    rm -rf "$RESOLVED_STATE_DIR"
    return 0
}

# ============================================================
# 写入 / 验证
# ============================================================

# 把上游 DNS 写进本工具的 drop-in。
# 不直接改 resolved.conf：那是 systemd 包的 conffile，改它会让 apt 升级时
# 弹 dpkg 提示，选错就把配置丢了（07 模块里的同类理由）。
_resolved_write_dropin() {
    local dns="$1" tmp
    mkdir -p "$RESOLVED_DROPIN_DIR" || return 1
    tmp="$(mktemp)" || return 1
    {
        printf '# 由 Linux 一键配置脚本生成，请勿手工编辑\n'
        printf '# 生成方式: 「systemd-resolved → 启用 systemd-resolved」\n'
        printf '[Resolve]\n'
        if [[ -n "${dns// /}" ]]; then
            printf 'DNS=%s\n' "$dns"
        fi
        # 明确清空 FallbackDNS：默认值会退到编译进二进制的公共 DNS，
        # 与「保留现状」相悖，出问题时也不好排查。
        printf 'FallbackDNS=\n'
    } >"$tmp" || { rm -f "$tmp"; return 1; }
    install -m 0644 "$tmp" "$RESOLVED_OUR_DROPIN" || { rm -f "$tmp"; return 1; }
    rm -f "$tmp"
    return 0
}

# 让 /etc/resolv.conf 指向 stub。
# 原子替换符号链接：先建临时链接再 rename，避免中间出现「文件不存在」的
# 瞬间 —— 那一瞬间所有 DNS 查询都会失败。
_resolved_link_resolv() {
    local target="$1" r="${RESOLV_CONF:-/etc/resolv.conf}" tmp
    if [[ -d "$r" ]]; then
        log_err "$r 是目录，无法替换为符号链接"
        return 1
    fi
    tmp="${r}.vansour.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp" 2>/dev/null || return 1
    if ! mv -T "$tmp" "$r" 2>/dev/null; then
        # 老 coreutils / busybox 没有 -T，退回两步式（窗口极短）
        rm -f "$tmp"
        ln -sfn "$target" "$r" || return 1
    fi
    return 0
}

# 写完后验证。三件事缺一不可：
#   服务在跑、resolv.conf 指向 stub、真实查询能通。
# 只查前两项会出现「服务好好的、配置也对、就是解析不出来」（上游不通）。
_resolved_verify() {
    _resolved_active || { printf 'systemd-resolved 没有在运行'; return 1; }

    local mode
    mode="$(_resolved_resolv_mode)"
    [[ "$mode" == "stub" ]] || { printf 'resolv.conf 未指向 stub（当前 %s）' "$mode"; return 1; }

    _resolved_nss_ok || { printf 'nsswitch.conf 的 hosts 行里没有 resolve'; return 1; }

    local i
    for ((i = 0; i < 10; i++)); do
        _resolved_probe_system && return 0
        sleep 1
    done
    printf '域名解析失败（%s）' "$RESOLVED_PROBE_NAME"
    return 1
}

# ============================================================
# 界面
# ============================================================
resolved_status() {
    local mode
    mode="$(_resolved_resolv_mode)"

    ui_section "服务"
    if _resolved_installed; then
        if _resolved_active; then
            ui_kv "systemd-resolved" "运行中"
        else
            ui_kv "systemd-resolved" "已安装，未运行"
        fi
    else
        ui_kv "systemd-resolved" "未安装"
    fi
    if _resolved_have_systemd; then
        ui_kv "开机自启" "$(systemctl is-enabled systemd-resolved 2>/dev/null || echo 未知)"
    else
        ui_kv "systemd" "未运行"
    fi

    ui_section "resolv.conf"
    ui_kv "路径" "${RESOLV_CONF:-/etc/resolv.conf}"
    ui_kv "模式" "$(_resolved_mode_label "$mode")"
    if [[ -L "${RESOLV_CONF:-/etc/resolv.conf}" ]]; then
        ui_kv "指向" "$(readlink "${RESOLV_CONF:-/etc/resolv.conf}" 2>/dev/null)"
    fi

    ui_section "上游 DNS（启用时将写入的固定值）"
    local dns
    dns="$(_resolved_upstream_dns | tr '\n' ' ')"
    ui_kv "Cloudflare / Google" "${dns% }"
    ui_kv "地址族" "IPv4 $(_resolved_has_ipv4 && echo 有 || echo 无) / IPv6 $(_resolved_has_ipv6 && echo 有 || echo 无)"
    if _resolved_nss_ok; then
        ui_kv "NSS" "nsswitch.conf 已启用 resolve"
    else
        ui_kv "NSS" "nsswitch.conf 的 hosts 行没有 resolve —— 普通程序不会走 resolved"
    fi

    ui_section "解析自测"
    if _resolved_probe_system; then
        ui_kv "$RESOLVED_PROBE_NAME" "解析正常"
    else
        ui_kv "$RESOLVED_PROBE_NAME" "解析失败"
    fi

    ui_section "冲突的本地解析器"
    local found=0 u holders
    while IFS= read -r u; do
        [[ -n "$u" ]] || continue
        found=1
        printf '  %s!%s %s（%s）\n' "$C_YELLOW" "$C_RESET" "$u" \
            "$(systemctl is-active "$u.service" 2>/dev/null || echo unknown)"
    done < <(_resolved_conflict_units)
    holders="$(_resolved_port53_holders)"
    if [[ -n "$holders" ]]; then
        found=1
        printf '  %s!%s 53 端口被占用: %s\n' "$C_YELLOW" "$C_RESET" "$(printf '%s' "$holders" | tr '\n' ' ')"
    fi
    (( found )) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    module_end
}

# ------------------------------------------------------------
# 启用
# ------------------------------------------------------------
resolved_enable() {
    require_root

    if ! _resolved_have_systemd; then
        module_begin "启用 systemd-resolved"
        log_err "当前系统没有运行 systemd，无法使用 systemd-resolved。"
        log_info "非 systemd 系统请用 unbound / dnsmasq 这类独立解析器。"
        module_end
        return 1
    fi

    module_begin "启用 systemd-resolved"

    # ---- 选上游（明文）----
    local items=() i
    for ((i = 0; i < ${#RESOLVED_DNS_NAMES[@]}; i++)); do
        items+=("${RESOLVED_DNS_NAMES[i]}|${RESOLVED_DNS_NOTES[i]}")
    done
    ui_menu "选择上游 DNS（明文）" items "← 放弃启用"
    ((UI_CHOICE < 0)) && return 0
    RESOLVED_DNS_CHOICE=$UI_CHOICE

    # 已经是目标状态就不折腾 —— 尤其不要因为「再跑一次」重启解析服务
    if _resolved_active && [[ "$(_resolved_resolv_mode)" == "stub" ]] \
       && [[ ! -e "$RESOLVED_CONF_FILE" ]] && _resolved_probe_system; then
        log_info "systemd-resolved 已经在运行，resolv.conf 已指向 stub，解析正常。"
        log_info "无需重复启用；上游由本模块写入的 $RESOLVED_OUR_DROPIN 决定。"
        log_info "要换上游请重新执行本功能并在第一步选择。"
        module_end
        return 0
    fi

    # ---- 冲突 ----
    local units=() pkgs=() u
    while IFS= read -r u; do [[ -n "$u" ]] && units+=("$u"); done < <(_resolved_conflict_units)
    local p
    while IFS= read -r p; do [[ -n "$p" ]] && pkgs+=("$p"); done < <(_resolved_conflict_pkgs)

    local removal=''
    if ((${#pkgs[@]})); then
        removal="$(_resolved_remove_simulate "${pkgs[@]}")"
        local bad
        if ! bad="$(_resolved_purge_guard "$removal")"; then
            log_err "卸载预览里包含关键包「$bad」，已中止，未做任何修改。"
            printf '%s\n' "$removal" | sed 's/^/    /'
            module_end
            return 1
        fi
    fi

    local holders
    holders="$(_resolved_port53_holders)"
    if [[ -n "$holders" ]]; then
        log_warn "53 端口被这些程序占用: $(printf '%s' "$holders" | tr '\n' ' ')"
        log_warn "它们可能与 resolved 争抢 53 端口，启用后解析可能不稳定。"
    fi

    local nss_ok=1
    _resolved_nss_ok || nss_ok=0

    # ---- 可达性探测 ----
    # 写进去之前先确认这些地址真的能解析，否则切换后必然解析失败，
    # 只能靠看门狗回滚收场。
    module_begin "探测上游 DNS"
    local unreachable=() need_skip=0 probe_rc=0 ip
    for ip in $(_resolved_upstream_dns); do
        _resolved_probe_server "$ip"
        probe_rc=$?
        case "$probe_rc" in
            0) log_ok "$ip 响应正常" ;;
            2) need_skip=1; break ;;
            *) log_warn "$ip 无响应"; unreachable+=("$ip") ;;
        esac
    done
    if ((need_skip)); then
        log_info "系统未装 dig/nslookup/host，跳过直连探测，改由应用后验证。"
    elif ((${#unreachable[@]})); then
        log_warn "以下 DNS 无响应: ${unreachable[*]}"
        if ! confirm "仍要继续吗?" n; then
            log_info "已取消，未做任何修改。"
            module_end
            return 0
        fi
    fi

    # ---- 预览 ----
    module_begin "启用 systemd-resolved · 确认"
    ui_section "当前状态"
    ui_kv "服务" "$(_resolved_active && echo 运行中 || echo 未运行)"
    ui_kv "resolv.conf" "$(_resolved_mode_label "$(_resolved_resolv_mode)")"
    ui_kv "IPv4 / IPv6" "$(_resolved_has_ipv4 && echo 有 || echo 无) / $(_resolved_has_ipv6 && echo 有 || echo 无)"
    ui_kv "服务商" "${RESOLVED_DNS_NAMES[RESOLVED_DNS_CHOICE]}"

    ui_section "将写入的上游 DNS（明文）"
    local d
    for d in $(_resolved_upstream_dns); do
        printf '  %s%s%s\n' "$C_BCYAN" "$d" "$C_RESET"
    done

    ui_section "将执行"
    printf '  1. 写入 %s\n' "$RESOLVED_OUR_DROPIN"
    printf '  2. 启用并启动 systemd-resolved\n'
    printf '  3. 把 %s 指向 stub-resolv.conf\n' "${RESOLV_CONF:-/etc/resolv.conf}"
    printf '  4. 真实查询验证，失败自动回滚\n'

    if ((${#units[@]})) || ((${#pkgs[@]})); then
        ui_section "将停止并卸载的冲突服务"
        for u in "${units[@]}"; do
            printf '  %s-%s %s.service\n' "$C_RED" "$C_RESET" "$u"
        done
        if ((${#pkgs[@]})); then
            printf '\n'
            ui_section "将卸载的软件包（含连带依赖）"
            printf '%s\n' "$removal" | sed 's/^/  /'
        fi
    fi

    ui_section "将删除的配置（全新部署）"
    local found_conf=0 cf
    if [[ -e "$RESOLVED_CONF_FILE" ]]; then
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$RESOLVED_CONF_FILE"
    fi
    shopt -s nullglob
    for cf in "$RESOLVED_DROPIN_DIR"/*; do
        [[ -f "$cf" ]] || continue
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$cf"
    done
    shopt -u nullglob
    ((found_conf)) || printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"

    ui_section "不会改动"
    printf '  %s不启用 DoT，只走明文 53 端口%s\n' "$C_DIM" "$C_RESET"
    printf '  %s%s 会改成指向 stub 的符号链接（原内容已快照）%s\n' \
        "$C_DIM" "${RESOLV_CONF:-/etc/resolv.conf}" "$C_RESET"
    if ((!nss_ok)); then
        printf '\n'
        log_warn "nsswitch.conf 的 hosts 行没有 resolve，普通程序不会走 resolved。"
        log_info "启用后仍需把 nsswitch 的 hosts 行加上 resolve，否则查询会绕过它。"
    fi

    printf '\n'
    log_warn "启用后若解析失败，症状是「能 ping IP 但打不开网页」，请留意。"
    if ! confirm "确认启用?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 快照 + 看门狗 ----
    module_begin "启用 systemd-resolved · 执行"
    if ! _resolved_snapshot; then
        log_err "无法保存现场快照，为安全起见不做任何修改。"
        module_end
        return 1
    fi
    log_ok "现场已保存到 $RESOLVED_STATE_DIR"

    # 从改第一个文件起就有解析中断的风险，看门狗必须在动手前就挂上
    if ! _resolved_watchdog_arm; then
        log_err "无法启动自动回滚看门狗，为避免失联不做任何修改。"
        _resolved_watchdog_cleanup
        module_end
        return 1
    fi

    # ---- 1. 安装（如果需要）----
    if ! _resolved_installed; then
        ui_section "安装 systemd-resolved"
        pkg_refresh >/dev/null 2>&1 || true
        if ! pkg_install systemd-resolved; then
            log_err "安装 systemd-resolved 失败，正在回滚..."
            _resolved_watchdog_cleanup
            _resolved_rollback
            module_end
            return 1
        fi
        if ! _resolved_installed; then
            log_err "安装后仍找不到 resolvectl，正在回滚..."
            _resolved_watchdog_cleanup
            _resolved_rollback
            module_end
            return 1
        fi
        log_ok "已安装 systemd-resolved"
    fi

    # ---- 2. 清空原有配置，再写我们那一份 ----
    # 全新部署语义：主配置与 drop-in 目录下的所有文件都删掉，只留
    # $RESOLVED_OUR_DROPIN。保留主配置的话，它的 DNS= 会被 drop-in
    # 覆盖（同名键后者胜），但其它键会继续生效，等于配置来自两处，
    # 排查时很难判断到底以谁为准。
    ui_section "清空并写入配置"
    rm -f "$RESOLVED_CONF_FILE" 2>/dev/null || true
    files_clear_dir "$RESOLVED_DROPIN_DIR"
    log_ok "已清空 $RESOLVED_CONF_FILE 与 $RESOLVED_DROPIN_DIR"

    local dns
    dns="$(_resolved_upstream_dns | tr '\n' ' ')"
    dns="${dns% }"
    if ! _resolved_write_dropin "$dns"; then
        log_err "写入 $RESOLVED_OUR_DROPIN 失败，正在回滚..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi
    log_ok "已写入上游 DNS: $dns"

    # ---- 3. 启用并启动 ----
    ui_section "启动服务"
    systemctl enable systemd-resolved >/dev/null 2>&1 || true
    # 用 enable + restart，不用 enable --now：包安装过程可能已把服务拉起，
    # --now 对已在跑的服务不会重启，刚写的 drop-in 就加载不进去。
    if ! systemctl restart systemd-resolved 2>/dev/null; then
        log_err "启动 systemd-resolved 失败，正在回滚..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi
    log_ok "服务已启动"

    # ---- 4. 切换 resolv.conf ----
    # 先确认 stub 文件真的生成了再切链接，否则会得到一个悬空链接，
    # 所有 DNS 查询瞬间失败。
    local i
    for ((i = 0; i < 20; i++)); do
        [[ -s "$RESOLVED_STUB" ]] && break
        sleep 0.5
    done
    if [[ ! -s "$RESOLVED_STUB" ]]; then
        log_err "没有生成 $RESOLVED_STUB，正在回滚..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi

    ui_section "切换 resolv.conf"
    if ! _resolved_link_resolv "$RESOLVED_STUB"; then
        log_err "写入 ${RESOLV_CONF:-/etc/resolv.conf} 失败，正在回滚..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi
    log_ok "已指向 $RESOLVED_STUB"

    # ---- 5. 验证 ----
    ui_section "验证解析"
    local why=''
    if ! why="$(_resolved_verify)"; then
        log_err "验证未通过（$why），正在回滚..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi
    log_ok "解析正常，systemd-resolved 已接管。"

    # ---- 6. 卸载冲突服务 ----
    if ((${#units[@]})) || ((${#pkgs[@]})); then
        ui_section "移除冲突服务"
        for u in "${units[@]}"; do
            if systemctl stop "$u.service" >/dev/null 2>&1; then
                log_ok "已停止 $u"
            fi
            systemctl disable "$u.service" >/dev/null 2>&1 || true
        done
        if ((${#pkgs[@]})); then
            case "$DISTRO_FAMILY" in
                debian)
                    DEBIAN_FRONTEND=noninteractive apt-get remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                        || { log_err "卸载失败，正在回滚..."; _resolved_watchdog_cleanup; _resolved_rollback; module_end; return 1; }
                    ;;
                rhel)
                    dnf remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                        || { log_err "卸载失败，正在回滚..."; _resolved_watchdog_cleanup; _resolved_rollback; module_end; return 1; }
                    ;;
                *)
                    log_warn "当前发行版不支持自动卸载，请手动移除: ${pkgs[*]}"
                    ;;
            esac
            log_ok "已卸载: ${pkgs[*]}"
        fi

        # 卸载可能把刚验证过的解析链路弄坏，必须再验一次
        local post=''
        if ! post="$(_resolved_verify)"; then
            log_err "卸载冲突服务后验证失败（$post），正在回滚..."
            _resolved_watchdog_cleanup
            _resolved_rollback
            module_end
            return 1
        fi
        log_ok "卸载后复验通过。"
    fi

    # ---- 7. 确认 ----
    ui_section "确认解析"
    printf '\n'
    log_warn "请立刻在另一个窗口测试: getent hosts example.com / 打开网页。"
    log_warn "若 ${RESOLVED_WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚。"
    printf '\n'
    if confirm "解析是否正常？" y; then
        _resolved_watchdog_confirm
        _resolved_watchdog_cleanup
        log_ok "已确认，看门狗已撤销。"
    else
        log_info "正在立即回滚（不等看门狗）..."
        _resolved_watchdog_cleanup
        _resolved_rollback
        module_end
        return 1
    fi

    ui_section "完成"
    ui_kv "resolv.conf" "$(_resolved_mode_label "$(_resolved_resolv_mode)")"
    ui_kv "上游 DNS" "$(_resolved_upstream_dns | tr '\n' ' ' | sed 's/ *$//')"
    ui_kv "传输方式" "明文 53（未启用 DoT）"
    if ! _resolved_nss_ok; then
        printf '\n'
        log_warn "nsswitch.conf 里没有 resolve，普通程序仍不会使用 systemd-resolved。"
        log_info "请手动在 /etc/nsswitch.conf 的 hosts 行加入 resolve。"
    fi
    ui_kv "清除本工具配置" "rm -f $RESOLVED_OUR_DROPIN"
    module_end
}

menu_resolved() {
    local items=(
        "状态查看|服务 / resolv.conf 模式 / 上游 DNS / 冲突解析器"
        "启用 systemd-resolved|选择上游并接管 DNS 解析，带自动回滚"
    )
    local fns=(resolved_status resolved_enable)
    run_submenu "systemd-resolved" items fns
}

register_module "resolved" "systemd-resolved" "menu_resolved" "DNS 解析 / 上游选择"
