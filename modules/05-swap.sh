#!/usr/bin/env bash
# ============================================================
# 模块: Swap 管理（zram）
# id: swap
#
# 用 systemd-zram-generator 管理压缩内存盘作为 swap。
#
# 为什么是 zram 而不是 swapfile：
#   zram 把换出的页压缩后留在内存里，不碰磁盘。同样的换出量，
#   磁盘 I/O 变成 CPU 压缩解压，机械盘和慢速云盘上差距尤其明显。
#   代价是换出内容不可持久、压缩比取决于数据本身（通常 2:1 ~ 3:1）。
#
# 本模块做三件事：
#   1. 写 /etc/systemd/zram-generator.conf，按内存比例配置 zram0
#   2. 应用后验证 /dev/zram0 真的出现并挂成了 swap
#   3. 可选：清理旧的文件形式 swap（/swapfile 与 fstab 条目）
#
# 配置按「全新部署」语义：主配置文件与 conf.d 下的文件整份替换，
# 写入前做快照，失败自动回滚。
# ============================================================

SWAP_ZRAM_CONF="${SWAP_ZRAM_CONF:-/etc/systemd/zram-generator.conf}"
SWAP_ZRAM_CONF_D="${SWAP_ZRAM_CONF_D:-/etc/systemd/zram-generator.conf.d}"
SWAP_STATE_DIR="${SWAP_STATE_DIR:-/run/vansour-swap}"
SWAP_WATCHDOG_UNIT="${SWAP_WATCHDOG_UNIT:-vansour-swap-rollback}"
SWAP_WATCHDOG_DELAY="${SWAP_WATCHDOG_DELAY:-120}"
SWAP_SYSCTL_CONF="${SWAP_SYSCTL_CONF:-/etc/sysctl.d/99-linux-toolkit-swap.conf}"
SWAP_SWAPPINESS="${SWAP_SWAPPINESS:-100}"
SWAP_FSTAB="${SWAP_FSTAB:-/etc/fstab}"
SWAP_FILE="${SWAP_FILE:-/swapfile}"

# zram 大小的分子/分母，默认内存的一半。
# zram-generator 的默认值就是 min(ram/2, 4096)，这里显式写出来，
# 便于用户看清；上限 4096 MiB 是上游给桌面机的经验值。
ZRAM_RATIO_NUM="${ZRAM_RATIO_NUM:-1}"
ZRAM_RATIO_DEN="${ZRAM_RATIO_DEN:-2}"
ZRAM_MAX_MB="${ZRAM_MAX_MB:-4096}"

# swappiness 在纯 zram 场景下通常调高：换出到内存盘比换出到磁盘便宜，
# 宁可多换出一些，把页缓存留给磁盘读。
# 但如果有真实磁盘 swap 兜底，调太高会频繁换出到慢盘，所以那个值只
# 在「系统上只剩 zram」时使用。

# ============================================================
# 取数
# ============================================================
_swap_mem_mb() {
    local kb
    kb="$(awk '/^MemTotal:/ { print $2; exit }' /proc/meminfo 2>/dev/null)"
    [[ "$kb" =~ ^[0-9]+$ ]] && ((kb >= 2048)) || return 1
    printf '%s' "$((kb / 1024))"
}

# 按比例算出 zram 大小（MiB），上限 ZRAM_MAX_MB
_swap_zram_size_mb() {
    local mem ratio
    mem="$(_swap_mem_mb)" || return 1
    ratio=$((mem * ZRAM_RATIO_NUM / ZRAM_RATIO_DEN))
    ((ratio > ZRAM_MAX_MB)) && ratio="$ZRAM_MAX_MB"
    ((ratio >= 64)) || ratio=64
    printf '%s' "$ratio"
}

_swap_human_mb() {
    awk -v m="${1:-0}" 'BEGIN{
        if      (m >= 1048576) printf "%.1f TB", m / 1048576;
        else if (m >= 1024)    printf "%.1f GB", m / 1024;
        else                   printf "%d MB", m;
    }'
}

_swap_human_kb() {
    awk -v k="${1:-0}" 'BEGIN{
        if      (k >= 1048576) printf "%.1f GB", k / 1048576;
        else if (k >= 1024)    printf "%.0f MB", k / 1024;
        else                   printf "%.0f KB", k;
    }'
}

# /proc/swaps 里文件形式的 swap（排除分区与 zram）
_swap_active_files() {
    awk 'NR > 1 && $1 ~ /^\// && $1 !~ /^\/dev\// { print $1 }' /proc/swaps 2>/dev/null
}

_swap_active_all() {
    awk 'NR > 1 { print $1 }' /proc/swaps 2>/dev/null
}

_swap_is_active() {
    local path="$1"
    awk -v p="$path" 'NR > 1 && $1 == p { f = 1 } END { exit !f }' /proc/swaps 2>/dev/null
}

# ------------------------------------------------------------
# zram 探测
# ------------------------------------------------------------
_swap_zram_pkg_installed() {
    case "$DISTRO_FAMILY" in
        debian) dpkg-query -W -f='${Status}' systemd-zram-generator 2>/dev/null | grep -q 'install ok installed' ;;
        rhel)   rpm -q systemd-zram-generator >/dev/null 2>&1 ;;
        *)      return 1 ;;
    esac
}

_swap_zram_generator_present() {
    [[ -x /usr/lib/systemd/system-generators/zram-generator ]]
}

# 当前生效的 zram swap 设备（/dev/zramN）
_swap_zram_devices() {
    awk 'NR > 1 && $1 ~ /^\/dev\/zram/ { print $1 }' /proc/swaps 2>/dev/null
}

_swap_zram_sysfs() {
    local dev="${1##*/}"
    [[ -r "/sys/block/$dev/disksize" ]] || return 1
    local bytes
    bytes="$(cat "/sys/block/$dev/disksize" 2>/dev/null)"
    [[ "$bytes" =~ ^[0-9]+$ ]] || return 1
    printf '%s' "$((bytes / 1048576))"
}

# fstab 里指向该文件的条目
_swap_fstab_lines() {
    local path="$1"
    [[ -r "$SWAP_FSTAB" ]] || return 0
    awk -v p="$path" '$1 == p && $3 == "swap" { printf "%d\t%s\n", NR, $0 }' "$SWAP_FSTAB"
}

# 删掉指向该文件的 fstab 行
_swap_fstab_clean() {
    local path="$1" tmp
    [[ -n "$(_swap_fstab_lines "$path")" ]] || return 0
    tmp="$(mktemp)" || return 1
    if awk -v p="$path" '!($1 == p && $3 == "swap")' "$SWAP_FSTAB" >"$tmp"; then
        if install_keep_mode "$tmp" "$SWAP_FSTAB"; then
            rm -f "$tmp"
            return 0
        fi
    fi
    rm -f "$tmp"
    return 1
}

# 关闭并删除文件形式的 swap
_swap_teardown_file() {
    local path="$1"

    if _swap_is_active "$path"; then
        if swapoff "$path" 2>/dev/null; then
            log_ok "已关闭 $path"
        else
            log_err "swapoff $path 失败"
            return 1
        fi
    else
        log_info "$path 当前未启用，跳过 swapoff"
    fi

    [[ -e "$path" ]] || return 0
    if rm -f "$path"; then
        log_ok "已删除 $path"
        return 0
    fi
    log_err "删除失败: $path"
    return 1
}

# ------------------------------------------------------------
# 展示
# ------------------------------------------------------------
_swap_show_table() {
    local name type size used prio
    printf '  %s%s%s\n' "$C_DIM" \
        "$(printf '%s %s %s %s %s' \
            "$(_pad_right "名称" 26)" "$(_pad_right "类型" 8)" \
            "$(_pad_right "大小" 10)" "$(_pad_right "已用" 10)" "优先级")" "$C_RESET"
    while read -r name type size used prio; do
        [[ "$name" == "Filename" ]] && continue
        printf '  %s %s %s %s %s\n' \
            "$(_pad_right "$name" 26)" "$(_pad_right "$type" 8)" \
            "$(_pad_right "$(_swap_human_kb "$size")" 10)" \
            "$(_pad_right "$(_swap_human_kb "$used")" 10)" "${prio:--}"
    done < /proc/swaps
}

# ------------------------------------------------------------
# 配置渲染 / 写入
# ------------------------------------------------------------
_swap_zram_render() {
    local size_mb="$1"
    printf '# 由 Linux 一键配置脚本生成，请勿手工编辑\n'
    printf '# 生成方式: 「Swap 管理 → 配置 zram」\n'
    printf '#\n'
    printf '# 大小按 MemTotal 的 %s/%s 计算，上限 %s MiB。\n' \
        "$ZRAM_RATIO_NUM" "$ZRAM_RATIO_DEN" "$ZRAM_MAX_MB"
    printf '# zram-size 里的 ram 是 MiB 单位的 MemTotal。\n\n'
    printf '[zram0]\n'
    printf 'zram-size = min(ram * %s / %s, %s)\n' \
        "$ZRAM_RATIO_NUM" "$ZRAM_RATIO_DEN" "$ZRAM_MAX_MB"
    # 优先级高于普通 swapfile（-1 到 -2），这样有磁盘 swap 兜底时
    # 系统优先用 zram，磁盘那份只在内存放不下时才用。
    printf 'swap-priority = 100\n'
    return 0
}

_swap_write_conf() {
    local tmp
    mkdir -p "$(dirname "$SWAP_ZRAM_CONF")" || return 1
    tmp="$(mktemp)" || return 1
    _swap_zram_render "$(_swap_zram_size_mb)" >"$tmp" || { rm -f "$tmp"; return 1; }
    install_keep_mode "$tmp" "$SWAP_ZRAM_CONF" || { rm -f "$tmp"; return 1; }
    rm -f "$tmp"
    return 0
}

_swap_write_sysctl() {
    mkdir -p "$(dirname "$SWAP_SYSCTL_CONF")" || return 1
    {
        printf '# 由 Linux 一键配置脚本生成\n'
        printf '# 有 zram 时 swappiness 调高：换出到内存盘比换出到磁盘便宜。\n'
        printf 'vm.swappiness = %s\n' "$SWAP_SWAPPINESS"
    } >"$SWAP_SYSCTL_CONF"
}

# ------------------------------------------------------------
# 快照 / 回滚
# ------------------------------------------------------------
_swap_snapshot() {
    local dir="$SWAP_STATE_DIR"
    local -a victims=("$SWAP_ZRAM_CONF" "$SWAP_SYSCTL_CONF")
    local f

    rm -rf "$dir"
    mkdir -p "$dir" || return 1

    # 整个 conf.d 目录与主配置。我们写入时会清空 conf.d，
    # 所以每个文件都得记下来（含我们自己那份，即使还不存在）。
    shopt -s nullglob
    for f in "$SWAP_ZRAM_CONF_D"/*; do
        [[ -f "$f" ]] || continue
        [[ "$f" == "$SWAP_ZRAM_CONF" ]] && continue
        victims+=("$f")
    done
    shopt -u nullglob

    files_snapshot "$dir/conf" "${victims[@]}" || return 1

    # 正在使用的 swap 设备，回滚时据此重新启用
    _swap_active_all >"$dir/active_swaps"
    # 旧 swapfile 的存在与 fstab 条目（回滚要恢复）
    if [[ -e "$SWAP_FILE" ]]; then printf '1\n' >"$dir/swapfile_existed"; else printf '0\n' >"$dir/swapfile_existed"; fi
    _swap_fstab_lines "$SWAP_FILE" >"$dir/fstab_lines"
    return 0
}

_swap_rollback() {
    local dir="$SWAP_STATE_DIR"

    if [[ ! -d "$dir" ]]; then
        log_warn "找不到现场快照 $dir，无法自动回滚。"
        return 1
    fi

    log_info "正在回滚到变更前的状态..."

    # 1) 停掉 zram，避免与恢复后的 swapfile 抢占
    local dev
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        swapoff "$dev" 2>/dev/null || true
    done < <(_swap_zram_devices)

    # 2) 配置文件还原
    files_restore "$dir/conf"

    # 3) fstab 里指向旧 swapfile 的条目还原
    if [[ -s "$dir/fstab_lines" ]]; then
        local n text
        while IFS=$'\t' read -r n text; do
            [[ -n "$text" ]] || continue
            printf '%s\n' "$text" >>"$SWAP_FSTAB"
        done <"$dir/fstab_lines"
    fi

    # 4) 旧 swapfile 若还启用着、文件也在，重新 swapon
    if [[ -f "$dir/swapfile_existed" ]] && [[ "$(cat "$dir/swapfile_existed")" == "1" ]] \
       && [[ -e "$SWAP_FILE" ]]; then
        if grep -qxF "$SWAP_FILE" "$dir/active_swaps" 2>/dev/null; then
            swapon "$SWAP_FILE" 2>/dev/null || true
        fi
    fi

    # 5) 让 zram-generator 按恢复后的配置重建设备
    systemctl daemon-reload >/dev/null 2>&1 || true
    systemctl restart systemd-zram-setup@zram0.service >/dev/null 2>&1 || true

    rm -rf "$dir"
    log_ok "回滚完成。"
    return 0
}

# ============================================================
# 看门狗（与其它模块同一套做法）
# ============================================================
_swap_watchdog_arm() {
    local script="$SWAP_STATE_DIR/rollback.sh"
    mkdir -p "$SWAP_STATE_DIR" || return 1

    {
        printf '#!/usr/bin/env bash\nset -uo pipefail\n'
        declare -f have_cmd log_info log_warn log_ok log_err log_debug \
                    _swap_zram_devices _swap_rollback files_restore \
                    _ts _log_write _log_rotate
        # 脚本带 set -u：每个被引用的变量都必须有确定的值
        printf 'SWAP_STATE_DIR=%q\n' "$SWAP_STATE_DIR"
        printf 'SWAP_ZRAM_CONF=%q\n' "$SWAP_ZRAM_CONF"
        printf 'SWAP_ZRAM_CONF_D=%q\n' "$SWAP_ZRAM_CONF_D"
        printf 'SWAP_SYSCTL_CONF=%q\n' "$SWAP_SYSCTL_CONF"
        printf 'SWAP_FSTAB=%q\n' "$SWAP_FSTAB"
        printf 'SWAP_FILE=%q\n' "$SWAP_FILE"
        printf 'C_RESET=%q C_GREEN=%q C_YELLOW=%q C_BRED=%q C_CYAN=%q C_DIM=%q\n' \
            "${C_RESET:-}" "${C_GREEN:-}" "${C_YELLOW:-}" "${C_BRED:-}" "${C_CYAN:-}" "${C_DIM:-}"
        printf 'LOG_LEVEL=%q LOG_MAX_BYTES=%q LOG_FILE=%q\n' \
            "${LOG_LEVEL:-info}" "${LOG_MAX_BYTES:-1048576}" "${LOG_FILE:-/var/log/linux-toolkit.log}"
        printf '\n'
        printf 'if [[ -e %q ]]; then\n' "$SWAP_STATE_DIR/confirmed"
        printf '  echo "已确认 swap 正常，跳过回滚"\n'
        printf 'else\n'
        printf '  echo "未在时限内确认，开始自动回滚"\n'
        printf '  _swap_rollback\n'
        printf 'fi\n'
        printf 'rm -rf %q\n' "$SWAP_STATE_DIR"
    } >"$script" || return 1
    chmod +x "$script" || return 1

    have_cmd systemctl || return 1
    systemctl reset-failed "$SWAP_WATCHDOG_UNIT.timer" "$SWAP_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    systemd-run --unit="$SWAP_WATCHDOG_UNIT" --on-active="$SWAP_WATCHDOG_DELAY" \
        --description="swap 配置看门狗（超时自动回滚）" \
        /bin/bash "$script" >/dev/null 2>&1 || {
        log_err "无法启动看门狗（systemd-run 失败）。"
        return 1
    }
    log_ok "看门狗已启动：${SWAP_WATCHDOG_DELAY} 秒内未确认则自动回滚。"
    return 0
}

_swap_watchdog_confirm() {
    mkdir -p "$SWAP_STATE_DIR" && : >"$SWAP_STATE_DIR/confirmed" || return 1
    systemctl stop "$SWAP_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$SWAP_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$SWAP_WATCHDOG_UNIT.timer" "$SWAP_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    return 0
}

_swap_watchdog_cleanup() {
    systemctl stop "$SWAP_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$SWAP_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$SWAP_WATCHDOG_UNIT.timer" "$SWAP_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    rm -rf "$SWAP_STATE_DIR"
    return 0
}

# ============================================================
# 验证
# ============================================================
# zram 生效的判据：/dev/zram0 出现在 /proc/swaps 里。
# 不看 systemd-zram-setup@zram0.service 的 active 状态 —— 它是一次性
# 单元，执行完就是 inactive(dead) 而 RemainAfterExit 未必为真，
# 拿它当判据会把成功误判成失败。
_swap_verify() {
    local devs
    devs="$(_swap_zram_devices)"
    [[ -n "$devs" ]] || { printf '/proc/swaps 里没有 /dev/zramN'; return 1; }
    return 0
}

# ============================================================
# 1) 状态查看
# ============================================================
swap_status() {
    local mem size
    ui_section "内存"
    if mem="$(_swap_mem_mb)"; then
        ui_kv "物理内存" "${mem} MB"
        size="$(_swap_zram_size_mb)"
        ui_kv "建议 zram" "$(_swap_human_mb "$size")  (内存 $((ZRAM_RATIO_NUM * 100 / ZRAM_RATIO_DEN))%，上限 ${ZRAM_MAX_MB} MB)"
    else
        ui_kv "物理内存" "读不到"
    fi

    ui_section "当前生效的 Swap"
    if [[ -n "$(_swap_active_all)" ]]; then
        _swap_show_table
    else
        printf '  %s未启用任何 swap%s\n' "$C_DIM" "$C_RESET"
    fi

    ui_section "zram"
    if _swap_zram_pkg_installed; then
        ui_kv "软件包" "systemd-zram-generator 已安装"
    else
        ui_kv "软件包" "systemd-zram-generator 未安装"
    fi
    local devs
    devs="$(_swap_zram_devices | tr '\n' ' ')"
    ui_kv "已生效设备" "${devs:-无}"
    if [[ -r "$SWAP_ZRAM_CONF" ]]; then
        ui_kv "配置文件" "$SWAP_ZRAM_CONF"
    else
        ui_kv "配置文件" "未写入"
    fi
    local zsize
    if zsize="$(_swap_zram_sysfs /dev/zram0)"; then
        ui_kv "zram0 大小" "$(_swap_human_mb "$zsize")"
    fi

    ui_section "Swappiness"
    ui_kv "当前值" "$(sysctl -n vm.swappiness 2>/dev/null || echo 未知)"
    if [[ -e "$SWAP_SYSCTL_CONF" ]]; then
        ui_kv "本脚本配置" "$SWAP_SYSCTL_CONF"
    else
        ui_kv "本脚本配置" "未写入"
    fi

    ui_section "旧的文件形式 Swap"
    local files others=()
    files="$(_swap_active_files)"
    if [[ -n "$files" ]]; then
        while IFS= read -r f; do printf '  %s\n' "$f"; done <<<"$files"
        printf '  %s可执行「清理旧 swapfile」把它们换成 zram%s\n' "$C_DIM" "$C_RESET"
    else
        printf '  %s无%s\n' "$C_DIM" "$C_RESET"
    fi

    if [[ -e "$SWAP_FILE" ]]; then
        ui_kv "$SWAP_FILE" "存在"
    fi
    local lines
    lines="$(_swap_fstab_lines "$SWAP_FILE")"
    if [[ -n "$lines" ]]; then
        while IFS=$'\t' read -r _ text; do
            printf '  %sfstab:%s %s\n' "$C_YELLOW" "$C_RESET" "$text"
        done <<<"$lines"
    fi

    module_end
}

# ============================================================
# 2) 配置 zram
# ============================================================
swap_zram_enable() {
    require_root

    module_begin "配置 zram"

    if ! [[ -d /run/systemd/system ]]; then
        log_err "zram-generator 需要 systemd，当前系统未运行 systemd。"
        module_end
        return 1
    fi

    local mem size
    if ! mem="$(_swap_mem_mb)"; then
        log_err "读不到 /proc/meminfo 里的 MemTotal，算不出 zram 大小。"
        module_end
        return 1
    fi
    size="$(_swap_zram_size_mb)"

    ui_section "当前状态"
    ui_kv "物理内存" "${mem} MB"
    ui_kv "将分配" "$(_swap_human_mb "$size")  (内存 $((ZRAM_RATIO_NUM * 100 / ZRAM_RATIO_DEN))%)"
    ui_kv "优先级" "100（高于磁盘 swapfile）"
    local devs
    devs="$(_swap_zram_devices | tr '\n' ' ')"
    ui_kv "当前 zram" "${devs:-无}"

    ui_section "将写入"
    ui_kv "文件" "$SWAP_ZRAM_CONF"
    _swap_zram_render "$size" | sed 's/^/  /'

    ui_section "将删除的配置（全新部署）"
    local found=0 f
    if [[ -e "$SWAP_ZRAM_CONF" ]]; then
        found=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$SWAP_ZRAM_CONF"
    fi
    shopt -s nullglob
    for f in "$SWAP_ZRAM_CONF_D"/*; do
        [[ -f "$f" ]] || continue
        found=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
    done
    shopt -u nullglob
    ((found)) || printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"

    ui_section "将同时设置"
    printf '  %s*%s swappiness = %s（换出到内存盘比换出到磁盘便宜）\n' \
        "$C_GREEN" "$C_RESET" "$SWAP_SWAPPINESS"

    ui_section "不会改动"
    printf '  %s不卸载任何软件包，不动分区表%s\n' "$C_DIM" "$C_RESET"
    printf '  %s不删除现有的 swapfile（要清理请用「清理旧 swapfile」）%s\n' "$C_DIM" "$C_RESET"

    printf '\n'
    if ! confirm "确认配置 zram?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 快照 + 看门狗 ----
    module_begin "配置 zram · 执行"
    if ! _swap_snapshot; then
        log_err "无法保存现场快照，为安全起见不做任何修改。"
        module_end
        return 1
    fi
    log_ok "现场已保存到 $SWAP_STATE_DIR"

    if ! _swap_watchdog_arm; then
        log_err "无法启动自动回滚看门狗，为避免失联不做任何修改。"
        _swap_watchdog_cleanup
        module_end
        return 1
    fi

    # ---- 1. 安装 zram-generator ----
    if ! _swap_zram_generator_present; then
        ui_section "安装 systemd-zram-generator"
        case "$DISTRO_FAMILY" in
            debian|rhel) pkg_install systemd-zram-generator || true ;;
            *) log_warn "当前发行版不支持自动安装 systemd-zram-generator。" ;;
        esac
        if ! _swap_zram_generator_present; then
            log_err "安装后仍找不到 zram-generator，正在回滚..."
            _swap_watchdog_cleanup
            _swap_rollback
            module_end
            return 1
        fi
        log_ok "已安装 systemd-zram-generator"
    fi

    # ---- 2. 清空并写入配置 ----
    ui_section "写入配置"
    files_clear_dir "$SWAP_ZRAM_CONF_D" "$SWAP_ZRAM_CONF"
    if ! _swap_write_conf; then
        log_err "写入 $SWAP_ZRAM_CONF 失败，正在回滚..."
        _swap_watchdog_cleanup
        _swap_rollback
        module_end
        return 1
    fi
    log_ok "已写入 $SWAP_ZRAM_CONF"

    if ! _swap_write_sysctl; then
        log_err "写入 $SWAP_SYSCTL_CONF 失败，正在回滚..."
        _swap_watchdog_cleanup
        _swap_rollback
        module_end
        return 1
    fi
    log_ok "已写入 $SWAP_SYSCTL_CONF"

    # ---- 3. 生成并启用设备 ----
    ui_section "生成 zram 设备"
    # generator 在 daemon-reload 时运行，把配置变成 systemd-zram-setup@zram0.service
    systemctl daemon-reload >/dev/null 2>&1 || true
    if ! systemctl start systemd-zram-setup@zram0.service >/dev/null 2>&1; then
        # 设备可能已在运行，start 一个已完成的 oneshot 不算失败
        log_debug "systemd-zram-setup@zram0.service 启动返回非零，继续验证"
    fi
    sysctl --system >/dev/null 2>&1 || true

    # ---- 4. 验证 ----
    local why='' i
    for ((i = 0; i < 20; i++)); do
        if why="$(_swap_verify)"; then break; fi
        sleep 0.5
    done

    if ! _swap_verify >/dev/null 2>&1; then
        log_err "验证未通过（$why），正在回滚..."
        log_info "排查: systemctl status systemd-zram-setup@zram0.service"
        log_info "      zramctl"
        _swap_watchdog_cleanup
        _swap_rollback
        module_end
        return 1
    fi
    log_ok "zram 已生效。"

    ui_section "当前状态"
    _swap_show_table

    # ---- 5. 确认 ----
    ui_section "确认"
    printf '\n'
    log_warn "请确认: free -h / zramctl 输出正常。"
    log_warn "若 ${SWAP_WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚。"
    printf '\n'
    if confirm "swap 是否正常？" y; then
        _swap_watchdog_confirm
        _swap_watchdog_cleanup
        log_ok "已确认，看门狗已撤销。"
    else
        log_info "正在立即回滚（不等看门狗）..."
        _swap_watchdog_cleanup
        _swap_rollback
        module_end
        return 1
    fi

    local sw
    sw="$(sysctl -n vm.swappiness 2>/dev/null)"
    if [[ "$sw" == "$SWAP_SWAPPINESS" ]]; then
        log_ok "vm.swappiness = $sw"
    else
        log_warn "vm.swappiness 实际是 ${sw:-未知}，不是 $SWAP_SWAPPINESS —— 有更高优先级的配置盖住了它。"
        log_info "排查: sysctl -n vm.swappiness; grep -rn swappiness /etc/sysctl.conf /etc/sysctl.d/"
    fi

    module_end
}

# ============================================================
# 3) 清理旧 swapfile
#
# 只处理文件形式的 swap（/proc/swaps 里以 / 开头的条目）。
# 分区与其它 zram 设备不入选。
# ============================================================
swap_clean_file() {
    require_root

    local candidates=() f
    while IFS= read -r f; do
        [[ -n "$f" ]] && candidates+=("$f")
    done < <(_swap_active_files)

    # 管理路径即使没启用也要能删（可能只剩 fstab 条目）
    if [[ -f "$SWAP_FILE" ]] || [[ -n "$(_swap_fstab_lines "$SWAP_FILE")" ]] || _swap_is_active "$SWAP_FILE"; then
        local dup=0
        for f in ${candidates[@]+"${candidates[@]}"}; do
            [[ "$f" == "$SWAP_FILE" ]] && dup=1
        done
        ((dup)) || candidates+=("$SWAP_FILE")
    fi

    module_begin "清理旧 swapfile"
    if ((${#candidates[@]} == 0)); then
        log_info "没有文件形式的 swap，无需清理。"
        module_end
        return 0
    fi

    # 删完还剩什么 swap（分区与 zram 都保留）
    local remaining=() in_list
    while IFS= read -r f; do
        [[ -z "$f" ]] && continue
        in_list=0
        for f2 in "${candidates[@]}"; do [[ "$f2" == "$f" ]] && in_list=1; done
        ((in_list)) || remaining+=("$f")
    done < <(_swap_active_all)

    ui_section "将要删除"
    local total_mb=0 sz
    for f in "${candidates[@]}"; do
        if [[ -f "$f" ]]; then
            sz="$(stat -c %s "$f" 2>/dev/null)"
            [[ "$sz" =~ ^[0-9]+$ ]] && total_mb=$((total_mb + sz / 1048576))
            printf '  %s-%s %s（%s）\n' "$C_RED" "$C_RESET" "$f" \
                "$(_swap_human_mb "$((sz / 1048576))")"
        else
            printf '  %s-%s %s（文件不存在，只清理配置）\n' "$C_RED" "$C_RESET" "$f"
        fi
    done

    local lines any_fstab=0
    for f in "${candidates[@]}"; do
        lines="$(_swap_fstab_lines "$f")"
        [[ -n "$lines" ]] && any_fstab=1
    done
    if ((any_fstab)); then
        ui_section "$SWAP_FSTAB 中将移除的条目"
        for f in "${candidates[@]}"; do
            lines="$(_swap_fstab_lines "$f")"
            [[ -n "$lines" ]] || continue
            while IFS=$'\t' read -r n text; do
                printf '  %s-%s 第 %s 行: %s\n' "$C_RED" "$C_RESET" "$n" "$text"
            done <<<"$lines"
        done
    fi

    if ((${#remaining[@]} > 0)); then
        ui_section "不在删除范围（保留）"
        for f in "${remaining[@]}"; do printf '  %s\n' "$f"; done
    fi

    printf '\n'
    if ! confirm "确认删除这 ${#candidates[@]} 个 swapfile?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    module_begin "执行"
    local ok_n=0 bad_n=0 fail=0
    for f in "${candidates[@]}"; do
        if _swap_teardown_file "$f"; then
            ok_n=$((ok_n + 1))
        else
            bad_n=$((bad_n + 1))
            fail=1
        fi
        if ! _swap_fstab_clean "$f"; then
            log_err "清理 $SWAP_FSTAB 中指向 $f 的条目失败，请手动删除。"
            fail=1
        fi
    done

    ui_section "验证"
    for f in "${candidates[@]}"; do
        _swap_is_active "$f" && { log_err "$f 仍在 /proc/swaps 里"; fail=1; }
        [[ -e "$f" ]] && { log_err "$f 文件仍然存在"; fail=1; }
        [[ -n "$(_swap_fstab_lines "$f")" ]] && { log_err "$SWAP_FSTAB 里还有指向 $f 的条目"; fail=1; }
    done

    if ((fail)); then
        log_warn "有 $bad_n 个未能完整删除，请按上面的提示处理。"
        module_end
        return 1
    fi

    log_ok "已删除 ${ok_n} 个 swapfile。"

    ui_section "当前状态"
    if [[ -n "$(_swap_active_all)" ]]; then
        _swap_show_table
    else
        printf '  %s已无 swap%s\n' "$C_DIM" "$C_RESET"
        log_warn "现在没有任何 swap 在用。请确认「配置 zram」已经生效。"
    fi
    module_end
}

menu_swap() {
    local items=(
        "状态查看|zram / swap 用量 / swappiness"
        "配置 zram|按内存比例创建 zram0，写入 zram-generator.conf"
        "清理旧 swapfile|删除文件形式的 swap 与 fstab 条目"
    )
    local fns=(swap_status swap_zram_enable swap_clean_file)
    run_submenu "Swap 管理" items fns
}

register_module "swap" "Swap 管理" "menu_swap" "zram / swappiness"
