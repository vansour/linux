#!/usr/bin/env bash
# ============================================================
# 模块: 网络设置
# id: network
#
# 只管内核网络参数（BBR / 队列规则 / 缓冲区 / 并发）。
# DNS 与 /etc/resolv.conf 归 systemd-resolved 模块，两者不重叠。
# ============================================================
# ============================================================
# 网络优化 —— 全新部署
#
# 按「全新部署」的语义做：把 $SYSCTL_D 下所有网络配置清空，重新生成一份
# 完整配置（BBR + fq、按带宽延迟算的缓冲区、高并发参数）。
#
# 配置写在 $SYSCTL_D 下的单个文件里，整份覆盖，由本脚本独占管理。
# 不能改写成 /etc/sysctl.conf：systemd-sysctl 开机只读 sysctl.d/*.conf
# （Debian 13 的 procps 已把 /etc/sysctl.conf 整个移除），写那里重启即失效。
# 不做备份。改动前请自己确认清楚。
# ============================================================
SYSCTL_CONF="${SYSCTL_CONF:-/etc/sysctl.conf}"
SYSCTL_D="${SYSCTL_D:-/etc/sysctl.d}"
NET_CONF="${NET_CONF:-$SYSCTL_D/99-vansour-network.conf}"

_bbr_in_list() {
    local needle="$1"; shift
    local p
    for p in "$@"; do [[ "$p" == "$needle" ]] && return 0; done
    return 1
}

# 待删除清单：$SYSCTL_D 下所有 .conf，除了本脚本自己的管理文件。
# README.sysctl 之类不带 .conf 的不算配置文件，且由 procps 包提供，
# 删掉只会让 dpkg 报文件缺失，所以不在范围内。
_net_list_conflicts() {
    local f
    # 其它模块的托管文件不在删除范围：Swap 模块把 vm.swappiness 写在这里，
    # 删掉它当前值不会变（内核不重载），但重启后设置就丢了，
    # 而 Swap 模块的状态页还会显示「未写入」。
    # 按 basename 比对而不是绝对路径：SYSCTL_D 被改指到别处时
    # （chroot / 容器 / 测试），硬编码的 /etc/sysctl.d/... 匹配不上，
    # 排除就静默失效了。
    local keep_names=(
        "${NET_CONF##*/}"
        "${OTHER_SYSCTL_CONF:-99-vansour-swap.conf}"
        # 旧版本的文件名，若还在也一并保留，交由 Swap 模块自己清理
        "${OTHER_SYSCTL_CONF_LEGACY:-99-linux-toolkit-swap.conf}"
    )
    keep_names[1]="${keep_names[1]##*/}"
    keep_names[2]="${keep_names[2]##*/}"
    local k skip
    shopt -s nullglob
    for f in "$SYSCTL_D"/*.conf; do
        skip=0
        for k in "${keep_names[@]}"; do
            [[ "${f##*/}" == "$k" ]] && { skip=1; break; }
        done
        ((skip)) || printf '%s\n' "$f"
    done
    shopt -u nullglob
}

# ------------------------------------------------------------
# 内核支持
# ------------------------------------------------------------
_bbr_supported() {
    # 内容形如 "reno cubic bbr"，按空白拆成数组逐个比对
    local avail=()
    read -ra avail < /proc/sys/net/ipv4/tcp_available_congestion_control 2>/dev/null
    _bbr_in_list bbr ${avail[@]+"${avail[@]}"}
}

_bbr_ensure_module() {
    _bbr_supported && return 0

    have_cmd modprobe || return 1
    modprobe tcp_bbr 2>/dev/null || true
    _bbr_supported && {
        # 内核模块形式的需要开机自动加载
        if [[ -d /etc/modules-load.d ]]; then
            printf 'tcp_bbr\n' >/etc/modules-load.d/bbr.conf 2>/dev/null || true
            BBR_WROTE_MODULES_LOAD=1
        fi
        return 0
    }
    return 1
}

# ------------------------------------------------------------
# 按带宽和延迟算参数
#
# BDP（带宽延迟积，字节）= 带宽(Mbps) × 延迟(ms) × 125
#   推导: Mbps → 字节/秒 是 ×1e6/8 = ×125000；ms → 秒 是 ÷1000；
#         合起来 ×125。这个值就是「填满管道需要多少数据在途」。
# 套接字缓冲区必须 ≥ BDP，否则接收窗口会成为吞吐瓶颈。
# ------------------------------------------------------------
_bbr_calc() {
    local bw="$1" rtt="$2"

    local bdp=$(( bw * rtt * 125 ))
    (( bdp < 212992 ))    && bdp=212992        # 地板：不低于内核默认 rmem_max
    (( bdp > 536870912 )) && bdp=536870912     # 天花板：512MB，避免离谱值

    BBR_BUF="$bdp"

    # tcp_rmem/tcp_wmem 中间那列是初始值，取缓冲的 1/4
    local def=$(( bdp / 4 ))
    (( def < 87380 ))   && def=87380
    (( def > 4194304 )) && def=4194304
    BBR_DEF="$def"

    # 网卡收包队列随带宽线性放宽（纯上限，不预分配内存）
    local nback=$(( bw * 64 ))
    (( nback < 1000 ))   && nback=1000
    (( nback > 300000 )) && nback=300000
    BBR_NETDEV_BACKLOG="$nback"

    # fs.file-max 只升不降 —— 有些系统的现值是内核上限哨兵
    # （9223372036854775807），写小等于把限制调窄了
    local cur
    cur="$(sysctl -n fs.file-max 2>/dev/null || echo 0)"
    local fmax=1048576
    (( cur > fmax )) && fmax=$cur
    BBR_FILEMAX="$fmax"

    BBR_BDP_RAW=$(( bw * rtt * 125 ))
}

_bbr_render() {
    local bw="$1" rtt="$2"

    cat <<EOF
# 由 Linux 一键配置脚本生成，请勿手工编辑
# 依据: 带宽 ${bw} Mbps，延迟 ${rtt} ms
# BDP = ${bw} × ${rtt} × 125 = ${BBR_BDP_RAW} 字节（未截断值）

# ---- 拥塞控制 ----
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr

# ---- 缓冲区（按 BDP 计算，${BBR_BUF} 字节）----
net.core.rmem_max = ${BBR_BUF}
net.core.wmem_max = ${BBR_BUF}
net.ipv4.tcp_rmem = 4096 ${BBR_DEF} ${BBR_BUF}
net.ipv4.tcp_wmem = 4096 ${BBR_DEF} ${BBR_BUF}
net.ipv4.tcp_slow_start_after_idle = 0
net.ipv4.tcp_notsent_lowat = 131072
net.ipv4.tcp_mtu_probing = 1

# ---- 高并发 ----
net.core.somaxconn = 65535
net.ipv4.tcp_max_syn_backlog = 65535
net.core.netdev_max_backlog = ${BBR_NETDEV_BACKLOG}
net.ipv4.ip_local_port_range = 1024 65535
net.ipv4.tcp_tw_reuse = 1
net.ipv4.tcp_fin_timeout = 15
net.ipv4.tcp_syncookies = 1
net.ipv4.tcp_max_tw_buckets = 65536
net.ipv4.tcp_fastopen = 3
fs.file-max = ${BBR_FILEMAX}
EOF
}

# ------------------------------------------------------------
# 应用 / 验证 / 回滚
# ------------------------------------------------------------

# 现场备份到临时目录。
# 不用「变量存内容」的写法：$(cat file) 会吃掉结尾换行，写回时无法还原成
# 原样（md5 对不上）。cp -a 才是字节级保真。
_net_snapshot() {
    NET_SNAP_DIR="$(mktemp -d)"
    local f

    while IFS= read -r f; do
        [[ -n "$f" ]] || continue
        cp -a "$f" "$NET_SNAP_DIR/$(basename "$f")" 2>/dev/null || true
    done < <(_net_list_conflicts)

    # 这两个用固定名，不放同一层，避免与上面的 basename 撞名
    [[ -e "$SYSCTL_CONF" ]] && cp -a "$SYSCTL_CONF" "$NET_SNAP_DIR/_sysctl_conf" 2>/dev/null
    [[ -e "$NET_CONF" ]]    && cp -a "$NET_CONF"    "$NET_SNAP_DIR/_ours" 2>/dev/null
    return 0
}

_net_rollback() {
    local f

    [[ -n "${NET_SNAP_DIR:-}" && -d "$NET_SNAP_DIR" ]] || return 0

    # 还原被删掉的配置文件
    shopt -s nullglob
    for f in "$NET_SNAP_DIR"/*.conf; do
        cp -a "$f" "$SYSCTL_D/$(basename "$f")" 2>/dev/null || true
    done
    shopt -u nullglob

    # 还原 /etc/sysctl.conf（原本没有就得删掉，不能留个我们没建的文件）
    if [[ -e "$NET_SNAP_DIR/_sysctl_conf" ]]; then
        cp -a "$NET_SNAP_DIR/_sysctl_conf" "$SYSCTL_CONF" 2>/dev/null
    else
        rm -f "$SYSCTL_CONF"
    fi

    # 还原我们自己的管理文件（本来没有就删掉）
    if [[ -e "$NET_SNAP_DIR/_ours" ]]; then
        cp -a "$NET_SNAP_DIR/_ours" "$NET_CONF" 2>/dev/null
    else
        rm -f "$NET_CONF"
    fi

    if [[ -n "${BBR_WROTE_MODULES_LOAD:-}" ]]; then
        rm -f /etc/modules-load.d/bbr.conf
    fi

    rm -rf "$NET_SNAP_DIR"
    NET_SNAP_DIR=''

    sysctl --system >/dev/null 2>&1 || true
    return 0
}

# ------------------------------------------------------------
# 中断保护
#
# 全新部署的执行窗口是「快照 → 删光 sysctl.d → 写新配置 → 加载 → 验证」。
# 中途被 Ctrl-C 或 SSH 断线打断时，回滚代码根本轮不到执行：配置已经删了，
# 快照还躺在没人知道路径的 /tmp 目录里。所以在这个窗口内挂信号处理，
# 收到信号先还原现场再退出。
#
# 快照还没建立时（_net_rollback 会自行判空返回）触发也是安全的。
# ------------------------------------------------------------
_net_arm_trap() {
    trap '_net_on_interrupt' INT TERM HUP
}

_net_disarm_trap() {
    trap - INT TERM HUP
}

_net_on_interrupt() {
    printf '\n'
    log_warn "收到中断信号，正在还原网络配置..."
    _net_rollback
    log_info "已恢复到变更前的配置。"
    exit 130
}

_net_verify() {
    local expect_buf="$1"
    local cc qd rm wm

    cc="$(sysctl -n net.ipv4.tcp_congestion_control 2>/dev/null)"
    qd="$(sysctl -n net.core.default_qdisc 2>/dev/null)"
    rm="$(sysctl -n net.core.rmem_max 2>/dev/null)"
    wm="$(sysctl -n net.core.wmem_max 2>/dev/null)"

    [[ "$cc" == "bbr" ]] || { printf '拥塞控制算法未生效: 期望 bbr，实际 %s\n' "$cc"; return 1; }
    [[ "$qd" == "fq" ]]  || { printf '队列规则未生效: 期望 fq，实际 %s\n' "$qd"; return 1; }
    [[ "$rm" == "$expect_buf" ]] || { printf 'rmem_max 未生效: 期望 %s，实际 %s\n' "$expect_buf" "$rm"; return 1; }
    [[ "$wm" == "$expect_buf" ]] || { printf 'wmem_max 未生效: 期望 %s，实际 %s\n' "$expect_buf" "$wm"; return 1; }
    return 0
}

# ============================================================
# 网络优化（原 BBR 大类，扩展为网络配置大类）
# ============================================================
net_optimize() {
    local items=(
        "全新部署|清空网络配置后重建：BBR + fq + 调优 + 并发"
    )
    local fns=(net_deploy)
    run_submenu "网络优化" items fns
}

# ============================================================
# 全新部署
# ============================================================
net_deploy() {
    require_root

    module_begin "网络优化 · 全新部署"
    if ! _bbr_supported; then
        log_warn "当前内核未提供 bbr，尝试加载内核模块 ..."
        if ! _bbr_ensure_module; then
            log_err "内核不支持 BBR（需要 4.9 以上且已编译 tcp_bbr）。"
            log_info "当前可用算法: $(cat /proc/sys/net/ipv4/tcp_available_congestion_control 2>/dev/null)"
            module_end
            return 1
        fi
        log_ok "已加载 tcp_bbr 模块"
    fi
    ui_kv "内核" "$KERNEL"
    ui_kv "当前算法" "$(sysctl -n net.ipv4.tcp_congestion_control 2>/dev/null)"
    ui_kv "当前队列规则" "$(sysctl -n net.core.default_qdisc 2>/dev/null)"
    printf '\n'
    pause

    # ---- 采集输入 ----
    module_begin "全新部署 · 参数"
    printf '  %s带宽和延迟用来计算 BDP（带宽延迟积），决定缓冲区大小。%s\n' "$C_DIM" "$C_RESET"
    printf '  %s填错会导致缓冲区过大浪费内存或过小跑不满带宽。%s\n\n' "$C_DIM" "$C_RESET"

    local bw rtt
    while true; do
        if ! ask "服务器带宽 (Mbps)" "${NET_INPUT_BW:-}"; then
            log_info "输入中断，已取消。"
            module_end
            return 0
        fi
        bw="$REPLY"
        [[ "$bw" =~ ^[0-9]+$ ]] && (( bw >= 1 && bw <= 100000 )) && break
        log_warn "请输入 1-100000 之间的整数（Mbps）"
    done
    while true; do
        if ! ask "网络延迟 (ms)" "${NET_INPUT_RTT:-}"; then
            log_info "输入中断，已取消。"
            module_end
            return 0
        fi
        rtt="$REPLY"
        [[ "$rtt" =~ ^[0-9]+$ ]] && (( rtt >= 1 && rtt <= 5000 )) && break
        log_warn "请输入 1-5000 之间的整数（毫秒）"
    done

    _bbr_calc "$bw" "$rtt"

    # ---- 列出将被清空的配置 ----
    local victims=()
    while IFS= read -r f; do
        [[ -n "$f" ]] && victims+=("$f")
    done < <(_net_list_conflicts)

    # ---- 预览 ----
    module_begin "确认变更"
    ui_section "计算依据"
    ui_kv "带宽" "${bw} Mbps"
    ui_kv "延迟" "${rtt} ms"
    ui_kv "BDP" "${BBR_BDP_RAW} 字节"
    ui_kv "缓冲区" "${BBR_BUF} 字节 ($(awk -v b="$BBR_BUF" 'BEGIN{printf "%.1f MB", b/1048576}'))"

    ui_section "将要删除（$SYSCTL_D 下全部配置）"
    if (( ${#victims[@]} == 0 )); then
        printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"
    else
        for f in "${victims[@]}"; do
            printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
        done
    fi

    printf '  %s不带 .conf 的文件（如 README.sysctl）不属于配置文件，不在删除范围。%s\n' "$C_DIM" "$C_RESET"

    if [[ -e "$SYSCTL_CONF" ]]; then
        ui_section "将要删除"
        printf '  %s-%s %s（在加载顺序上排在 sysctl.d/ 之后，会盖掉新配置）\n' \
            "$C_RED" "$C_RESET" "$SYSCTL_CONF"
        printf '  %s其中与本功能无关的设置也会一并丢弃。%s\n' "$C_DIM" "$C_RESET"
    fi

    ui_section "将要写入 $NET_CONF"
    _bbr_render "$bw" "$rtt" | sed 's/^/  /'

    printf '\n'
    log_warn "全新部署：上述配置将被清空重建，不做备份，不可撤销。"
    if ! confirm "确认执行?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 应用 ----
    module_begin "应用配置"
    _net_snapshot
    _net_arm_trap      # 从这里开始删改配置，直到验证结束都要防中断

    local f n
    for f in "${victims[@]}"; do
        if rm -f "$f"; then log_ok "已删除 $f"; else log_err "删除失败: $f"; fi
    done

    if [[ -e "$SYSCTL_CONF" ]]; then
        if rm -f "$SYSCTL_CONF"; then
            log_ok "已删除 $SYSCTL_CONF"
        else
            log_err "删除 $SYSCTL_CONF 失败，其中的设置可能盖住新配置。"
        fi
    fi

    mkdir -p "$(dirname "$NET_CONF")"
    local tmp
    tmp="$(mktemp)"
    if ! _bbr_render "$bw" "$rtt" >"$tmp"; then
        log_err "生成配置失败，正在回滚..."
        rm -f "$tmp"
        _net_disarm_trap
        _net_rollback
        module_end
        return 1
    fi
    if ! install_keep_mode "$tmp" "$NET_CONF"; then
        log_err "写入失败，正在回滚..."
        rm -f "$tmp"
        _net_disarm_trap
        _net_rollback
        module_end
        return 1
    fi
    rm -f "$tmp"
    log_ok "已写入 $NET_CONF"

    # ---- 生效并验证 ----
    ui_section "加载并验证"
    sysctl --system >/dev/null 2>&1 || true

    if _net_verify "$BBR_BUF"; then
        log_ok "网络优化已生效。"
        _net_disarm_trap
        rm -rf "${NET_SNAP_DIR:-}"      # 已生效，现场快照不再需要
        NET_SNAP_DIR=''

        ui_section "当前状态"
        ui_kv "拥塞控制" "$(sysctl -n net.ipv4.tcp_congestion_control)"
        ui_kv "队列规则" "$(sysctl -n net.core.default_qdisc)"
        ui_kv "rmem_max" "$(sysctl -n net.core.rmem_max)"
        ui_kv "wmem_max" "$(sysctl -n net.core.wmem_max)"
        ui_kv "somaxconn" "$(sysctl -n net.core.somaxconn)"
        ui_kv "netdev_backlog" "$(sysctl -n net.core.netdev_max_backlog)"
        log_info "已建立的连接沿用旧算法，新建连接才走 BBR。"
    else
        log_err "验证未通过，正在回滚..."
        _net_disarm_trap
        _net_rollback
        log_warn "回滚后请手动检查: sysctl -n net.ipv4.tcp_congestion_control"
        module_end
        return 1
    fi

    module_end
}

menu_network() {
    local items=(
        "网络优化|BBR + fq / 调优 / 并发 全新部署"
    )
    local fns=(net_optimize)
    run_submenu "网络设置" items fns
}

register_module "network" "网络设置" "menu_network" "BBR / 内核网络参数"
