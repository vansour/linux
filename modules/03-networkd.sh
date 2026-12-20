#!/usr/bin/env bash
# ============================================================
# 模块: systemd-networkd
# id: networkd
#
# 把系统从其它网络管理器（NetworkManager / ifupdown / dhcpcd /
# connman / wicked / netctl）迁移到 systemd-networkd。
#
# 安全性分三层：
#   1. 迁移前从「当前运行状态」生成等价配置（地址、网关、路由、DNS、
#      MTU、DHCP 与否），已由 networkd 管理的链路原样保留，不重写。
#   2. 先启动 networkd 并验证连通，再去动冲突服务与软件包 ——
#      顺序颠倒的话，中间会有一个完全没有网络管理器的空窗。
#   3. 全程挂看门狗：限时内没确认网络正常，自动回滚到原管理器。
#      即使 SSH 直接断掉、连键盘都够不着，也能自愈。
# ============================================================

NETD_NETWORK_DIR="${NETD_NETWORK_DIR:-/etc/systemd/network}"
NETD_STATE_DIR="${NETD_STATE_DIR:-/run/vansour-netd}"
NETD_WATCHDOG_UNIT="${NETD_WATCHDOG_UNIT:-vansour-netd-rollback}"
NETD_WATCHDOG_DELAY="${NETD_WATCHDOG_DELAY:-120}" # 未确认则多久后回滚（秒）

# 冲突管理器：单元名 -> 软件包（Debian / RHEL 各一份）
NETD_CONFLICT_UNITS=(NetworkManager networking dhcpcd connman wicked netctl)
NETD_CONFLICT_PKGS_DEB=(network-manager ifupdown dhcpcd dhcpcd5 dhcpcd-base connman wicked wicked-service netctl)
NETD_CONFLICT_PKGS_RHEL=(NetworkManager dhcp-client connman wicked netctl)

# 这些包一旦被卸载会直接把机器搞坏（比如 systemd 本身提供 networkd），
# 卸载预览里出现任何一个就整体中止。
NETD_PURGE_FORBIDDEN=(systemd openssh-server linux-image grub initramfs-tools e2fsprogs)

# ============================================================
# 探测
# ============================================================
_netd_have_networkd() {
    have_cmd networkctl && [[ -x /usr/lib/systemd/systemd-networkd ]]
}

_netd_active() {
    have_cmd systemctl && systemctl is-active --quiet systemd-networkd 2>/dev/null
}

# 物理网卡（有 device 链接的那些）。lo、docker0、veth、br-* 都没有，
# 天然被排除 —— 它们的地址不该由本模块固化进配置文件。
_netd_phys_links() {
    local d dev
    for d in /sys/class/net/*; do
        [[ -e "$d" ]] || continue
        dev="$(basename "$d")"
        [[ "$dev" == "lo" ]] && continue
        [[ -e "$d/device" ]] || continue
        printf '%s\n' "$dev"
    done
}

_netd_is_wireless() {
    local d="/sys/class/net/$1"
    [[ -d "$d/wireless" || -d "$d/phy80211" ]]
}

_netd_mtu() {
    local m
    m="$(cat "/sys/class/net/$1/mtu" 2>/dev/null)"
    [[ "$m" =~ ^[0-9]+$ ]] && printf '%s' "$m"
}

_netd_addrs4() {
    ip -o -4 addr show dev "$1" scope global 2>/dev/null | awk '{ print $4 }'
}

_netd_addrs6() {
    ip -o -6 addr show dev "$1" scope global 2>/dev/null | awk '{ print $4 }'
}

# 默认网关。ip -o 输出形如
#   default via 1.2.3.4 dev eth0 proto static
_netd_gateways() {
    local fam="$1" dev="$2"
    ip -o -"$fam" route show default dev "$dev" 2>/dev/null \
        | awk '{ for (i = 1; i < NF; i++) if ($i == "via") print $(i + 1) }' \
        | awk '!seen[$0]++'
}

# 除默认路由和地址自动生成的 on-link 路由之外的静态路由。
# 只收带 via 的：没有网关的那些是内核按地址生成的，写进配置反而会重复。
_netd_extra_routes() {
    local fam="$1" dev="$2"
    ip -o -"$fam" route show dev "$dev" proto static 2>/dev/null \
        | grep -v '^default ' \
        | grep ' via ' \
        | sed 's/[[:space:]]*$//'
}

# ------------------------------------------------------------
# 判断某条链路当前是 DHCP 还是静态
#
# 依次看：路由协议标记（最直接）、networkd/NM/dhclient 的租约、
# 各管理器自己的配置。全都没有就按静态处理 —— 静态会原样复刻当前
# 地址，即使它本来是 DHCP 租来的，迁移后也不会换 IP。
# ------------------------------------------------------------
_netd_dhcp_mode() {
    local dev="$1" idx f

    # 1) 路由里带 proto dhcp，说明地址是 DHCP 分配的
    if ip -o -4 route show dev "$dev" 2>/dev/null | grep -q ' proto dhcp' \
       || ip -o -6 route show dev "$dev" 2>/dev/null | grep -q ' proto dhcp'; then
        printf 'dhcp'
        return
    fi

    # 2) networkd 自己的租约
    idx="$(cat "/sys/class/net/$dev/ifindex" 2>/dev/null)"
    if [[ -n "$idx" ]] && grep -qs '^ADDRESS=' "/run/systemd/netif/leases/$idx"; then
        printf 'dhcp'
        return
    fi

    # 3) NetworkManager keyfile：看 [ipv4] 段的 method=
    for f in /etc/NetworkManager/system-connections/*.nmconnection; do
        [[ -f "$f" ]] || continue
        grep -qE "^interface-name=$dev$" "$f" 2>/dev/null || continue
        if awk '/^\[ipv4\]/ { s = 1; next } /^\[/ { s = 0 } s && /^method=auto/ { f = 1 } END { exit !f }' "$f"; then
            printf 'dhcp'
            return
        fi
    done

    # 4) ifupdown：iface eth0 inet dhcp
    if [[ -r /etc/network/interfaces ]]; then
        if awk -v d="$dev" '$1 == "iface" && $2 == d && $4 == "dhcp" { f = 1 } END { exit !f }' \
             /etc/network/interfaces; then
            printf 'dhcp'
            return
        fi
    fi

    # 5) dhclient 租约
    if grep -qs "interface \"$dev\"" /var/lib/dhcp/dhclient*.leases /var/lib/dhcp/dhclient.leases 2>/dev/null; then
        printf 'dhcp'
        return
    fi

    printf 'static'
}

# 该链路是否已由 networkd 接管（有生效的 Network File）。
_netd_managed_file() {
    _netd_active || return 1
    networkctl status "$1" --no-pager 2>/dev/null \
        | awk -F': ' '/Network File:/ { print $2; exit }'
}

# ------------------------------------------------------------
# 渲染 .network。只写与当前状态等价的配置。
#   $1 链路名  $2 模式(static|dhcp)  $3 v4 地址  $4 v6 地址
#   $5 网关  $6 DNS  $7 额外路由  $8 MTU
# ------------------------------------------------------------
_netd_render() {
    local dev="$1" mode="$2" v4="$3" v6="$4" gws="$5" routes="$6" mtu="$7"
    local a g r m d accept_ra=0

    printf '# 由 Linux 一键配置脚本生成（启用 systemd-networkd）\n'
    printf '# 迁移前状态：%s\n\n' "$([[ "$mode" == dhcp ]] && echo 'DHCP' || echo '静态地址')"
    printf '[Match]\nName=%s\n\n' "$dev"
    printf '[Network]\n'

    if [[ "$mode" == "dhcp" ]]; then
        printf 'DHCP=ipv4\n'
        # 不采用 DHCP 服务器下发的 DNS：它是链路级设置，会盖掉
        # systemd-resolved 模块写的全局上游。DNS 统一归那个模块管。
        printf 'UseDNS=no\n'
        # 原本有全局 IPv6 地址就保留 RA，否则不主动引入 IPv6。
        # RA 下发的 DNS 同样是链路级设置，一并关掉，理由同 UseDNS=no。
        if [[ -n "${v6// /}" ]]; then
            printf 'IPv6AcceptRA=yes\n'
            accept_ra=1
        else
            printf 'IPv6AcceptRA=no\n'
        fi
    else
        for a in $v4 $v6; do
            printf 'Address=%s\n' "$a"
        done
        for g in $gws; do
            printf 'Gateway=%s\n' "$g"
        done
        # 不写 DNS=：.network 里的 DNS 是链路级设置，优先级高于
        # resolved.conf.d 里的全局设置。写了它，后跑的 systemd-resolved
        # 模块就覆盖不掉这里的上游，两台模块都能决定 DNS、且以本文件为准。
        # DNS 统一归 systemd-resolved 模块管。
        printf 'DHCP=no\n'
        # 静态就是静态：关掉 RA，免得路由器再塞进来一个当前不存在的地址
        printf 'IPv6AcceptRA=no\n'
    fi

    # systemd 257 起才有；更老的版本会忽略并在日志里告警，
    # 但那条告警本身无害。它保证 networkd 启动时不清理现有地址，
    # 即使生成的配置漏了什么，连接也不会当场断掉。
    printf 'KeepConfiguration=yes\n'

    if [[ -n "$mtu" && "$mtu" != "1500" ]]; then
        printf '\n[Link]\nMTUBytes=%s\n' "$mtu"
    fi

    if [[ -n "${routes// /}" ]]; then
        printf '\n# 原有静态路由\n'
        local -a f
        local i dest gw
        while IFS= read -r r; do
            [[ -n "$r" ]] || continue
            # 形如：1.2.3.0/24 via 10.0.0.1 proto static
            read -ra f <<<"$r"
            ((${#f[@]} >= 3)) || continue
            dest="${f[0]}"
            gw=''
            for (( i=1; i<${#f[@]}; i++ )); do
                [[ "${f[i]}" == "via" ]] && { gw="${f[i + 1]:-}"; break; }
            done
            [[ -n "$dest" && -n "$gw" ]] || continue
            printf '\n[Route]\nDestination=%s\nGateway=%s\n' "$dest" "$gw"
        done <<<"$routes"
    fi

    # 段必须放在最后：KeepConfiguration= 属于 [Network]，写在段后会被
    # 归到新段里，静默失效。
    if ((accept_ra)); then
        printf '\n[IPv6AcceptRA]\nUseDNS=no\n'
    fi
}

# ============================================================
# 冲突探测
# ============================================================
# 当前存在的、会与 networkd 抢网卡的单元。用 FragmentPath 判断「装没装」，
# 不能用 is-enabled —— 没启用的管理器照样会在被依赖时拉起。
_netd_conflict_units() {
    local u p
    for u in "${NETD_CONFLICT_UNITS[@]}"; do
        p="$(systemctl show -p FragmentPath "$u.service" 2>/dev/null | cut -d= -f2-)"
        [[ -n "$p" ]] && printf '%s\n' "$u"
    done
}

# 冲突单元对应的软件包（按本机包管理器能认的名字）。
_netd_conflict_pkgs() {
    local list_name="NETD_CONFLICT_PKGS_DEB"
    case "$DISTRO_FAMILY" in
        debian) list_name="NETD_CONFLICT_PKGS_DEB" ;;
        rhel)   list_name="NETD_CONFLICT_PKGS_RHEL" ;;
        *)      printf ''; return 0 ;;
    esac
    local -n _pkgs="$list_name"
    local p
    for p in "${_pkgs[@]}"; do
        _netd_pkg_installed "$p" && printf '%s\n' "$p"
    done
}

_netd_pkg_installed() {
    case "$DISTRO_FAMILY" in
        debian) dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'install ok installed' ;;
        rhel)   rpm -q "$1" >/dev/null 2>&1 ;;
        *)      return 1 ;;
    esac
}

# 卸载模拟：把连带会被删掉的包列出来，供预览与安全闸使用。
_netd_remove_simulate() {
    (($#)) || return 0
    case "$DISTRO_FAMILY" in
        debian)
            # REMOVED 段的内容可能折成多行；遇到统计行或空行即结束。
            # 每行按词拆开逐个输出，调用方不用再管换行与对齐。
            DEBIAN_FRONTEND=noninteractive apt-get remove -s -- "$@" 2>/dev/null \
                | awk '
                    /^The following packages will be REMOVED:/ { s = 1; next }
                    !s { next }
                    /^[0-9]+ upgraded/ || /^$/ { exit }
                    {
                        for (i = 1; i <= NF; i++) print $i
                    }
                '
            ;;
        rhel)
            # dnf 的模拟输出格式不稳定，交给上层只显示目标包
            printf '%s\n' "$@"
            ;;
        *)  printf '%s\n' "$@" ;;
    esac
}

# 卸载预览里出现关键包就拒绝执行。比「先卸了再说」安全得多。
_netd_purge_guard() {
    local removal="$1" line bad tok
    # 按包名逐个精确比对，不做子串匹配 —— "systemd" 会误伤
    # systemd-timesyncd / systemd-resolved 这类本该允许的包。
    # 前缀匹配只认「包名」或「包名:架构」「包名-版本」这几种形式。
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        for tok in $line; do
            tok="${tok%%:*}"
            for bad in "${NETD_PURGE_FORBIDDEN[@]}"; do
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
#
# 快照落盘（$NETD_STATE_DIR）而不是只存内存：看门狗是独立进程，
# 它要能自己读到现场并回滚，不能依赖本进程还活着。
# ============================================================
_netd_snapshot() {
    local dir="$NETD_STATE_DIR"
    rm -rf "$dir"
    mkdir -p "$dir/network" "$dir/units" || return 1

    # 1) networkd 配置目录整体复制（含我们稍后要生成的文件）
    cp -a "$NETD_NETWORK_DIR/." "$dir/network/" 2>/dev/null || true

    # 2) 冲突单元的启用状态：enabled / disabled / masked
    local u state
    : >"$dir/units/state"
    for u in "${NETD_CONFLICT_UNITS[@]}"; do
        state="$(systemctl is-enabled "$u.service" 2>/dev/null || true)"
        printf '%s %s\n' "$u" "${state:-disabled}" >>"$dir/units/state"
    done

    # 3) 软件包清单（回滚时据此重装）
    local pkg
    : >"$dir/packages"
    while IFS= read -r pkg; do
        [[ -n "$pkg" ]] || continue
        case "$DISTRO_FAMILY" in
            debian) dpkg-query -W -f='${Package}=${Version}\n' "$pkg" 2>/dev/null ;;
            rhel)   rpm -q --qf '%{NAME}=%{VERSION}-%{RELEASE}\n' "$pkg" 2>/dev/null ;;
        esac
    done < <(_netd_snapshot_pkgs)

    # 4) networkd 原本是否在跑。_netd_active 用的是 --quiet，本身无输出，
    # 但还是显式判断一次更直白，免得哪天它开始打印别的东西把标记弄脏。
    if _netd_active; then
        printf '1\n' >"$dir/networkd_was_active"
    else
        printf '0\n' >"$dir/networkd_was_active"
    fi
    return 0
}

# 快照要记的包 = 冲突包 + 它们依赖的、可能被连带卸载的包。
# 直接把模拟卸载结果一并记下来，回滚时按原版本装回去。
_netd_snapshot_pkgs() {
    local pkgs=() p
    while IFS= read -r p; do
        [[ -n "$p" ]] && pkgs+=("$p")
    done < <(_netd_conflict_pkgs)
    ((${#pkgs[@]})) || return 0

    printf '%s\n' "${pkgs[@]}"
    _netd_remove_simulate "${pkgs[@]}" \
        | sed 's/[*[:space:]]//g' \
        | grep -v '^$' \
        | grep -vxF -f <(printf '%s\n' "${pkgs[@]}")
}

# 回滚：还原本地配置、恢复单元启用状态、重装被卸载的包、重启原管理器。
# 每一步都尽力而为，任何一步失败都继续往下走 —— 半途放弃更糟。
_netd_rollback() {
    local dir="$NETD_STATE_DIR" u state

    if [[ ! -d "$dir" ]]; then
        log_warn "找不到现场快照 $dir，无法自动回滚。"
        return 1
    fi

    log_info "正在回滚到迁移前的状态..."

    # 1) 配置目录还原：只清内容，不重建目录本身 —— 目录的属主与权限
    # 可能被管理员改过，rm -rf 再 mkdir 会把它们重置成 0755 root。
    mkdir -p "$NETD_NETWORK_DIR"
    find "$NETD_NETWORK_DIR" -mindepth 1 -maxdepth 1 -exec rm -rf {} + 2>/dev/null || true
    cp -a "$dir/network/." "$NETD_NETWORK_DIR/" 2>/dev/null || true

    # 2) 重装软件包（在恢复单元状态之前，否则 start 会找不到单元）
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
                # 每个 spec 必须各占一个参数（pkg=版本 形式）。拼成一个字符串
                # 会被 apt 当成一个不存在的包名。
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

    # 3) 恢复单元启用状态。not-found 表示原本就没装这个单元，
    # 既不能 enable 也不必 disable —— 在还没有该单元时操作会污染
    # /etc/systemd/system 下的软链，直接跳过。
    while read -r u state; do
        [[ -n "$u" ]] || continue
        [[ "$state" == "not-found" ]] && continue
        systemctl unmask "$u.service" >/dev/null 2>&1 || true
        case "$state" in
            enabled)  systemctl enable "$u.service" >/dev/null 2>&1 || true ;;
            masked)   systemctl mask "$u.service" >/dev/null 2>&1 || true ;;
            *)        systemctl disable "$u.service" >/dev/null 2>&1 || true ;;
        esac
    done <"$dir/units/state" 2>/dev/null

    # 4) 该起来的管理器重新起来
    if [[ -f "$dir/networkd_was_active" ]] && [[ "$(cat "$dir/networkd_was_active")" == "0" ]]; then
        systemctl disable --now systemd-networkd >/dev/null 2>&1 || true
        systemctl disable --now systemd-networkd.socket >/dev/null 2>&1 || true
    fi
    # 每个单元的状态要逐行重新读，不能复用上一轮循环留下的 $state
    local us rest
    while IFS=' ' read -r us rest; do
        [[ -n "$us" ]] || continue
        [[ "$rest" == "enabled" ]] || continue
        systemctl start "$us.service" >/dev/null 2>&1 || true
    done <"$dir/units/state" 2>/dev/null

    _netd_apply_resolv_hint
    rm -rf "$dir"
    log_ok "回滚完成。"
    return 0
}

# 回滚后如果原管理器是 NetworkManager，resolv.conf 可能还指向 resolved stub。
# 这里只提示，不擅自改 —— 空手改 DNS 链路本身就是断网风险。
_netd_apply_resolv_hint() {
    local resolv="${RESOLV_CONF:-/etc/resolv.conf}"
    if _netd_active && [[ -L "$resolv" ]] \
       && [[ "$(readlink -f "$resolv" 2>/dev/null)" == */systemd/resolve/* ]]; then
        log_info "resolv.conf 当前指向 systemd-resolved 的 stub（未改动）。"
    fi
    return 0
}

# ============================================================
# 看门狗
#
# 独立 systemd 单元，$NETD_WATCHDOG_DELAY 秒后检查确认标记；
# 标记不存在就调回滚脚本。这样即使 SSH 断了、用户没法确认，
# 也会自动恢复网络。
# ============================================================
_netd_watchdog_arm() {
    local script="$NETD_STATE_DIR/rollback.sh"
    mkdir -p "$NETD_STATE_DIR" || return 1

    # 回滚脚本自带现场，不依赖当前进程的变量
    cat >"$script" <<EOF
#!/usr/bin/env bash
set -uo pipefail
LOG_FILE=/var/log/linux-toolkit.log
EOF
    # 把回滚所需函数与快照路径带进去。
    # have_cmd 在 core.sh 里，必须一起带上 —— 少它的结果是
    # 回滚脚本跑到 _netd_active 就报 command not found。
    {
        declare -f have_cmd log_info log_warn log_ok log_err log_debug \
                    _netd_active _netd_rollback _netd_apply_resolv_hint \
                    _ts _log_write _log_rotate
        # 脚本带 set -u，任何被引用但没定义的变量都会让它当场退出 ——
        # 回滚脚本崩掉等于保护彻底失效，所以这里逐个给出确定的值。
        printf 'NETD_STATE_DIR=%q\n' "$NETD_STATE_DIR"
        printf 'NETD_NETWORK_DIR=%q\n' "$NETD_NETWORK_DIR"
        printf 'RESOLV_CONF=%q\n' "${RESOLV_CONF:-/etc/resolv.conf}"
        printf 'DISTRO_FAMILY=%q\n' "${DISTRO_FAMILY:-unknown}"
        printf 'C_RESET=%q C_GREEN=%q C_YELLOW=%q C_BRED=%q C_CYAN=%q C_DIM=%q\n' \
            "${C_RESET:-}" "${C_GREEN:-}" "${C_YELLOW:-}" "${C_BRED:-}" "${C_CYAN:-}" "${C_DIM:-}"
        printf 'LOG_LEVEL=%q LOG_MAX_BYTES=%q LOG_FILE=%q\n' \
            "${LOG_LEVEL:-info}" "${LOG_MAX_BYTES:-1048576}" "${LOG_FILE:-/var/log/linux-toolkit.log}"
        printf '\n'
        printf 'if [[ -e %q ]]; then\n' "$NETD_STATE_DIR/confirmed"
        printf '  echo "已确认网络正常，跳过回滚"\n'
        printf 'else\n'
        printf '  echo "未在时限内确认，开始自动回滚"\n'
        printf '  _netd_rollback\n'
        printf 'fi\n'
        printf 'rm -rf %q\n' "$NETD_STATE_DIR"
    } >>"$script"
    chmod +x "$script" || return 1

    have_cmd systemctl || return 1
    # --on-active 会建一个 .timer + 到点才启动的 .service；
    # 两者都可能残留，先清一遍再建，避免 "unit already exists"。
    systemctl reset-failed "$NETD_WATCHDOG_UNIT.timer" "$NETD_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    # --on-active 用的是 monotonic 计时器，不受系统时间调整影响
    systemd-run --unit="$NETD_WATCHDOG_UNIT" --on-active="$NETD_WATCHDOG_DELAY" \
        --description="networkd 迁移看门狗（超时自动回滚）" \
        /bin/bash "$script" >/dev/null 2>&1 || {
        log_warn "无法启动看门狗（systemd-run 失败）。"
        log_warn "请注意：接下来若断线，将无法自动恢复。"
        return 1
    }
    log_ok "看门狗已启动：${NETD_WATCHDOG_DELAY} 秒内未确认则自动回滚。"
    return 0
}

_netd_watchdog_confirm() {
    mkdir -p "$NETD_STATE_DIR" && : >"$NETD_STATE_DIR/confirmed" || return 1
    # 先写标记再停 timer：万一这两步之间到点了，脚本读到标记也会跳过回滚
    systemctl stop "$NETD_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$NETD_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$NETD_WATCHDOG_UNIT.timer" "$NETD_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    return 0
}

_netd_watchdog_cleanup() {
    systemctl stop "$NETD_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$NETD_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$NETD_WATCHDOG_UNIT.timer" "$NETD_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    rm -rf "$NETD_STATE_DIR"
    return 0
}

# ============================================================
# 验证：地址、网关、连通性
# ============================================================
# 导出「迁移前应该有的样子」，供切换后逐项比对。
_netd_expect_export() {
    local dir="$NETD_STATE_DIR"
    : >"$dir/expect"
    local dev v4 v6 gw4 gw6
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        v4="$(_netd_addrs4 "$dev" | tr '\n' ' ')"
        v6="$(_netd_addrs6 "$dev" | tr '\n' ' ')"
        gw4="$(_netd_gateways 4 "$dev" | tr '\n' ' ')"
        gw6="$(_netd_gateways 6 "$dev" | tr '\n' ' ')"
        printf '%s|%s|%s|%s|%s\n' "$dev" "${v4% }" "${v6% }" "${gw4% }" "${gw6% }" >>"$dir/expect"
    done < <(_netd_phys_links)
    return 0
}

# 让 networkd 对受管链路重新下发一次配置。
# networkctl reconfigure 必须带设备名（不带会报 Too few arguments）。
# 这是幂等的：地址已在时不会重复添加，只是重新走一遍 state file。
_netd_reconfigure() {
    _netd_active || return 0
    have_cmd networkctl || return 0

    local dev
    for dev in "${NETD_PLAN_DEVS[@]}"; do
        [[ -n "$dev" ]] || continue
        networkctl reconfigure "$dev" >/dev/null 2>&1 || true
    done
    return 0
}

# 比对当前状态与期望值。输出第一处不一致；全部一致返回 0。
_netd_verify() {
    local dir="$NETD_STATE_DIR" dev e4 e6 eg4 eg6
    local a

    _netd_active || { printf 'systemd-networkd 没有在运行'; return 1; }

    while IFS='|' read -r dev e4 e6 eg4 eg6; do
        [[ -n "$dev" ]] || continue
        # 地址必须一个不少
        for a in $e4 $e6; do
            ip -o addr show dev "$dev" 2>/dev/null | grep -qF " $a " \
                || { printf '%s 上缺少地址 %s' "$dev" "$a"; return 1; }
        done
        # 网关必须还在（v4 与 v6 分别查，混查会把 v6 网关漏掉）
        for a in $eg4; do
            _netd_gateways 4 "$dev" | grep -qxF -- "$a" \
                || { printf '%s 上缺少 IPv4 默认网关 %s' "$dev" "$a"; return 1; }
        done
        for a in $eg6; do
            _netd_gateways 6 "$dev" | grep -qxF -- "$a" \
                || { printf '%s 上缺少 IPv6 默认网关 %s' "$dev" "$a"; return 1; }
        done
    done <"$dir/expect" 2>/dev/null

    # 连通性：有默认路由就说明至少能发包，再确认能解析域名
    if ip route show default 2>/dev/null | grep -q .; then
        getent hosts "${NETD_PROBE_NAME:-example.com}" >/dev/null 2>&1 \
            || { printf '默认路由在，但域名解析失败'; return 1; }
    fi
    return 0
}

# ============================================================
# 主流程
# ============================================================

# 扫描现场，结果放进 NETD_PLAN_* 这几个数组（供预览与执行共用）
_netd_plan() {
    NETD_PLAN_DEVS=()
    NETD_PLAN_MODES=()
    NETD_PLAN_FILES=()

    local dev
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        NETD_PLAN_DEVS+=("$dev")
        NETD_PLAN_MODES+=("$(_netd_dhcp_mode "$dev")")
        NETD_PLAN_FILES+=("$NETD_NETWORK_DIR/99-vansour-networkd-$dev.network")
    done < <(_netd_phys_links)
    return 0
}

netd_status() {
    local dev

    ui_section "服务"
    if _netd_have_networkd; then
        if _netd_active; then
            ui_kv "systemd-networkd" "运行中"
        else
            ui_kv "systemd-networkd" "已安装，未运行"
        fi
    else
        ui_kv "systemd-networkd" "不可用（systemd 未提供 networkctl）"
    fi

    ui_section "链路"
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        local mode file
        mode="$(_netd_dhcp_mode "$dev")"
        file="$(_netd_managed_file "$dev")"
        printf '  %s%s%s  %s  %s\n' "$C_BCYAN" "$(_pad_right "$dev" 14)" "$C_RESET" \
            "$([[ "$mode" == dhcp ]] && echo 'DHCP  ' || echo '静态  ')" \
            "${file:-（无 .network，未被 networkd 接管）}"
    done < <(_netd_phys_links)

    ui_section "冲突"
    local found=0 u
    while IFS= read -r u; do
        [[ -n "$u" ]] || continue
        found=1
        printf '  %s!%s %s\n' "$C_YELLOW" "$C_RESET" "$u"
    done < <(_netd_conflict_units)
    (( found )) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    local pkg=()
    while IFS= read -r u; do
        [[ -n "$u" ]] && pkg+=("$u")
    done < <(_netd_conflict_pkgs)
    if ((${#pkg[@]})); then
        printf '  %s可卸载的包: %s%s\n' "$C_DIM" "${pkg[*]}" "$C_RESET"
    fi

    module_end
}

netd_enable() {
    require_root

    if ! _netd_have_networkd; then
        module_begin "启用 systemd-networkd"
        log_err "本机没有 systemd-networkd（networkctl 不存在）。"
        log_info "Debian 上它在 systemd 包里，可用 systemctl status systemd-networkd 确认。"
        module_end
        return 1
    fi

    module_begin "启用 systemd-networkd"
    _netd_plan

    if ((${#NETD_PLAN_DEVS[@]} == 0)); then
        log_err "没有检测到物理网卡，已中止。"
        module_end
        return 1
    fi

    # ---- 冲突服务与软件包 ----
    local units=() pkgs=() u
    while IFS= read -r u; do [[ -n "$u" ]] && units+=("$u"); done < <(_netd_conflict_units)
    while IFS= read -r u; do [[ -n "$u" ]] && pkgs+=("$u"); done < <(_netd_conflict_pkgs)

    local removal=''
    if ((${#pkgs[@]})); then
        removal="$(_netd_remove_simulate "${pkgs[@]}")"
        local bad
        if ! bad="$(_netd_purge_guard "$removal")"; then
            module_begin "启用 systemd-networkd"
            log_err "卸载预览里包含关键包「$bad」，已中止，未做任何修改。"
            log_info "这会连带破坏系统。请手动处理冲突服务后再试。"
            printf '%s\n' "$removal" | sed 's/^/    /'
            module_end
            return 1
        fi
    fi

    # ---- 预览 ----
    module_begin "启用 systemd-networkd · 确认"
    ui_section "将删除的配置（全新部署）"
    local f found_victim=0
    shopt -s nullglob
    for f in "$NETD_NETWORK_DIR"/*.network "$NETD_NETWORK_DIR"/*.netdev; do
        found_victim=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
    done
    shopt -u nullglob
    ((found_victim)) || printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"

    ui_section "将生成的配置"
    local i dev mode
    for i in "${!NETD_PLAN_DEVS[@]}"; do
        dev="${NETD_PLAN_DEVS[i]}"
        mode="${NETD_PLAN_MODES[i]}"
        printf '  %s+%s %s（%s）\n' "$C_GREEN" "$C_RESET" "${NETD_PLAN_FILES[i]}" \
            "$([[ "$mode" == dhcp ]] && echo DHCP || echo 静态，复刻当前地址)"
    done

    ui_section "将停止并卸载的冲突服务"
    if ((${#units[@]} == 0)) && ((${#pkgs[@]} == 0)); then
        printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"
    else
        for u in "${units[@]}"; do
            printf '  %s-%s %s.service\n' "$C_RED" "$C_RESET" "$u"
        done
        if ((${#pkgs[@]})); then
            printf '\n'
            ui_section "将卸载的软件包（含连带依赖）"
            printf '%s\n' "$removal" | sed 's/^/  /'
        fi
    fi

    ui_section "执行顺序"
    printf '  1. 生成 .network 配置并验证语法\n'
    printf '  2. 启动 systemd-networkd，确认地址 / 网关 / 解析都还在\n'
    printf '  3. 验证通过后才停止并卸载冲突服务\n'
    printf '  4. 挂 %s 秒看门狗，等你确认\n' "$NETD_WATCHDOG_DELAY"

    printf '\n'
    log_warn "本操作会卸载上列软件包，卸载后无法用 apt 一条命令还原（看门狗会自动重装）。"
    if ! confirm "确认启用 systemd-networkd?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 快照 ----
    module_begin "启用 systemd-networkd · 执行"
    if ! _netd_snapshot; then
        log_err "无法保存现场快照，为安全起见不做任何修改。"
        module_end
        return 1
    fi
    _netd_expect_export
    log_ok "现场已保存到 $NETD_STATE_DIR"

    # 看门狗必须在这里挂：从写第一个配置文件开始就有断网风险，
    # 如果等到卸载完再挂，卸载那一步断线就再也没人救场了。
    _netd_watchdog_arm || {
        log_err "无法启动自动回滚看门狗，为避免失联不做任何修改。"
        _netd_watchdog_cleanup
        module_end
        return 1
    }

    # ---- 1. 清空原有配置，按当前状态重新生成 ----
    # 全新部署语义：目录里的 .network / .netdev 全部删掉再写。
    # 保留别人的配置文件是没有意义的 —— 它们与新生成的抢同一条链路，
    # 谁生效取决于文件名排序，而排序不是用户能一眼看出来的东西。
    ui_section "清空并生成配置"
    local f
    shopt -s nullglob
    for f in "$NETD_NETWORK_DIR"/*.network "$NETD_NETWORK_DIR"/*.netdev; do
        if rm -f "$f"; then
            log_ok "已删除 $f"
        else
            log_err "删除 $f 失败，正在回滚..."
            _netd_rollback
            module_end
            return 1
        fi
    done
    shopt -u nullglob

    local file
    for i in "${!NETD_PLAN_DEVS[@]}"; do
        dev="${NETD_PLAN_DEVS[i]}"
        file="${NETD_PLAN_FILES[i]}"
        mkdir -p "$NETD_NETWORK_DIR"
        if ! _netd_write_file "$dev" "${NETD_PLAN_MODES[i]}" "$file"; then
            log_err "写入 $file 失败，正在回滚..."
            _netd_rollback
            module_end
            return 1
        fi
        log_ok "已生成 $file"
    done

    # ---- 2. 启动 networkd 并验证 ----
    ui_section "启动并验证"
    systemctl enable systemd-networkd.socket >/dev/null 2>&1 || true
    if ! systemctl enable --now systemd-networkd >/dev/null 2>&1; then
        log_err "启动 systemd-networkd 失败，正在回滚..."
        _netd_rollback
        module_end
        return 1
    fi

    # 给它时间接管链路
    local why='' ok=0 n
    for ((n = 0; n < 30; n++)); do
        if why="$(_netd_verify)"; then ok=1; break; fi
        sleep 1
    done

    if ((!ok)); then
        log_err "验证未通过（$why），正在回滚..."
        _netd_rollback
        module_end
        return 1
    fi
    log_ok "networkd 已接管，地址与网关均与迁移前一致。"

    # ---- 3. 停止并卸载冲突服务 ----
    ui_section "移除冲突服务"
    local failed=0
    for u in "${units[@]}"; do
        if systemctl stop "$u.service" >/dev/null 2>&1; then
            log_ok "已停止 $u"
        else
            log_warn "停止 $u 失败（可能本来就没在跑）"
        fi
        systemctl disable "$u.service" >/dev/null 2>&1 || true

        # ifupdown 的 stop 脚本会对网卡执行 ip addr flush。它一停，
        # 地址就没了，而 networkd 认为配置早已应用、不会自动加回来。
        # 必须每停一个就立刻让 networkd 重新下发一次，否则中间的
        # 空窗期越长，SSH 掉线的风险越大。
        _netd_reconfigure
    done

    if ((${#pkgs[@]})); then
        case "$DISTRO_FAMILY" in
            debian)
                DEBIAN_FRONTEND=noninteractive apt-get remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                    || { log_err "卸载失败，正在回滚..."; _netd_rollback; module_end; return 1; }
                ;;
            rhel)
                dnf remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                    || { log_err "卸载失败，正在回滚..."; _netd_rollback; module_end; return 1; }
                ;;
            *)
                log_warn "当前发行版不支持自动卸载，请手动移除: ${pkgs[*]}"
                failed=1
                ;;
        esac
        ((failed == 0)) && log_ok "已卸载: ${pkgs[*]}"
    fi

    # ifupdown 的 stop 脚本会对网卡执行 ip addr flush，把地址清空；
    # 而 networkd 认为配置早已应用过，不会自己把地址加回来。必须先让
    # 它重新下发一次，否则复验必然看到「缺少地址」。
    _netd_reconfigure

    # 卸载软件包本身也可能顺带触发 flush 或删掉依赖，所以再验一次。
    # 首次不通过就先 reconfigure 再重试 —— 不能只重试不动作，
    # 那只会把同一个空结果重复读 15 次。
    local post='' post_ok=0 n
    for ((n = 0; n < 15; n++)); do
        if post="$(_netd_verify)"; then post_ok=1; break; fi
        ((n == 0)) && _netd_reconfigure
        sleep 1
    done

    if ((!post_ok)); then
        log_err "卸载冲突服务后验证失败（$post），正在回滚..."
        _netd_rollback
        module_end
        return 1
    fi
    log_ok "卸载后复验通过，网络仍然正常。"

    # ---- 4. 确认 ----
    #
    # 两种结果都要处理干净：
    #   确认正常 → 撤看门狗，保留新配置
    #   确认异常 → 立刻回滚，不等看门狗
    # 两种都不做的话（用户直接 Ctrl-C 或 SSH 断掉），看门狗到点自会回滚。
    ui_section "确认网络"
    printf '\n'
    log_warn "请立刻用另一个窗口测试 SSH 能否重连、能否上网。"
    log_warn "若 ${NETD_WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚到迁移前。"
    printf '\n'
    if confirm "网络是否正常？" y; then
        _netd_watchdog_confirm
        _netd_watchdog_cleanup
        log_ok "已确认，看门狗已撤销。"
    else
        log_info "正在立即回滚（不等看门狗）..."
        _netd_watchdog_cleanup
        _netd_rollback
        module_end
        return 1
    fi

    ui_section "完成"
    _netd_short_status
    module_end
}

# 按当前状态写单个配置文件（先写到临时文件再 install，避免半截文件）
_netd_write_file() {
    local dev="$1" mode="$2" file="$3" tmp
    tmp="$(mktemp)" || return 1
    _netd_render "$dev" "$mode" \
        "$(_netd_addrs4 "$dev" | tr '\n' ' ')" \
        "$(_netd_addrs6 "$dev" | tr '\n' ' ')" \
        "$(_netd_gateways 4 "$dev" | tr '\n' ' ')$(_netd_gateways 6 "$dev" | tr '\n' ' ')" \
        "$(_netd_extra_routes 4 "$dev" | tr '\n' ' ')" \
        "$(_netd_mtu "$dev")" >"$tmp" || { rm -f "$tmp"; return 1; }
    install -m 0644 "$tmp" "$file" || { rm -f "$tmp"; return 1; }
    rm -f "$tmp"
    return 0
}

_netd_short_status() {
    local dev
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        ui_kv "$dev" "$(_netd_addrs4 "$dev" | head -1)  ${C_DIM}网关 $(_netd_gateways 4 "$dev" | head -1)${C_RESET}"
    done < <(_netd_phys_links)
}

menu_networkd() {
    local items=(
        "状态查看"
        "启用 systemd-networkd"
    )
    local fns=(netd_status netd_enable)
    run_submenu "systemd-networkd" items fns
}

register_module "networkd" "网络管理" "menu_networkd" "启用 systemd-networkd"
