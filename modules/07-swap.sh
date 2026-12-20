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
#   1. 删掉系统上所有 swap（文件、分区、fstab 条目），彻底切到 zram
#   2. 写 /etc/systemd/zram-generator.conf，大小 = 内存 MB − 1
#   3. 应用后验证 /dev/zram0 真的出现并挂成了 swap
#
# 「配置 zram」是一步到位的：先清空所有 swap 再建 zram，不保留
# swapfile。清理范围是 /proc/swaps 里的全部条目加 fstab 里的 swap 行，
# 逐个在预览里列出来 —— 仍然是明确识别的目标，不做无差别清空。
#
# 配置按「全新部署」语义：主配置文件与 conf.d 下的文件整份替换，
# 写入前做快照，失败自动回滚。
# ============================================================

SWAP_ZRAM_CONF="${SWAP_ZRAM_CONF:-/etc/systemd/zram-generator.conf}"
SWAP_ZRAM_CONF_D="${SWAP_ZRAM_CONF_D:-/etc/systemd/zram-generator.conf.d}"
SWAP_STATE_DIR="${SWAP_STATE_DIR:-/run/vansour-swap}"
SWAP_WATCHDOG_UNIT="${SWAP_WATCHDOG_UNIT:-vansour-swap-rollback}"
SWAP_WATCHDOG_DELAY="${SWAP_WATCHDOG_DELAY:-120}"
SWAP_SYSCTL_CONF="${SWAP_SYSCTL_CONF:-/etc/sysctl.d/99-vansour-swap.conf}"
# 旧版本写的同一个文件，启用时顺手清掉 —— 两份并存时后加载的那份赢，
# 留着会让 swappiness 的实际取值取决于文件名排序。
SWAP_SYSCTL_LEGACY="${SWAP_SYSCTL_LEGACY:-/etc/sysctl.d/99-linux-toolkit-swap.conf}"
SWAP_SWAPPINESS="${SWAP_SWAPPINESS:-100}"
SWAP_FSTAB="${SWAP_FSTAB:-/etc/fstab}"
SWAP_FILE="${SWAP_FILE:-/swapfile}"

# swappiness：系统上只剩 zram 时，换出到内存盘比换出到磁盘便宜，
# 宁可多换出一些，把页缓存留给磁盘读。

# ============================================================
# 取数
# ============================================================
_swap_mem_mb() {
    local kb
    kb="$(awk '/^MemTotal:/ { print $2; exit }' /proc/meminfo 2>/dev/null)"
    [[ "$kb" =~ ^[0-9]+$ ]] && ((kb >= 2048)) || return 1
    printf '%s' "$((kb / 1024))"
}

# zram 大小 = 内存 MB − 1。
# 减 1 是为了让 zram 的设备容量略小于物理内存，避免内核在极端压力下
# 把「可换出的空间」算成与内存等量而失去余量。
_swap_zram_size_mb() {
    local mem
    mem="$(_swap_mem_mb)" || return 1
    ((mem > 64)) || mem=65
    printf '%s' "$((mem - 1))"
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

# 清掉系统上所有 swap，一个不留。
#   swapoff 全部条目（含分区、zram、旧 swapfile）
#   fstab 里所有 swap 行一并移除（第三字段为 swap 的行）
#   /proc/swaps 里指向普通文件的条目，文件本身也删掉
#
# 回滚所需的 fstab 原文由调用方在动手前快照，这里只管清干净。
_swap_clear_all() {
    local entry type fail=0

    # 先把文件清单抓下来。swapoff 之后 /proc/swaps 就空了，
    # 那时再去读 _swap_active_files 只会得到空列表 —— 文件永远删不掉。
    local -a files=()
    local f
    while IFS= read -r f; do
        [[ -n "$f" ]] && files+=("$f")
    done < <(_swap_active_files)

    # 1) 全部 swapoff
    while read -r entry type _; do
        [[ -n "$entry" ]] || continue
        [[ "$entry" == "Filename" ]] && continue
        if swapoff "$entry" 2>/dev/null; then
            log_ok "已关闭 $entry（$type）"
        else
            log_err "swapoff $entry 失败"
            fail=1
        fi
    done < /proc/swaps

    # /swapfile 即使没在 /proc/swaps 里（比如只是 fstab 留着条目、
    # 或上次 swapoff 后没删），只要文件在也该清掉 —— 预览里也是这么列的。
    if [[ -e "$SWAP_FILE" ]]; then
        local dup=0
        for f in ${files[@]+"${files[@]}"}; do
            [[ "$f" == "$SWAP_FILE" ]] && dup=1
        done
        ((dup)) || files+=("$SWAP_FILE")
    fi

    # 2) 删掉文件形式的 swap 文件本身（分区不能删，
    #    它的数据在块设备上，swapoff 就够了）
    for f in ${files[@]+"${files[@]}"}; do
        if rm -f "$f" 2>/dev/null; then
            log_ok "已删除 $f"
        else
            log_err "删除 $f 失败"
            fail=1
        fi
    done

    # 3) fstab 里所有 swap 行
    if [[ -r "$SWAP_FSTAB" ]] && grep -qE '^[^#]*[[:space:]]swap[[:space:]]' "$SWAP_FSTAB"; then
        local tmp
        tmp="$(mktemp)" || return 1
        if awk '!(NF >= 3 && $3 == "swap")' "$SWAP_FSTAB" >"$tmp" \
           && install_keep_mode "$tmp" "$SWAP_FSTAB"; then
            log_ok "已移除 $SWAP_FSTAB 中的 swap 条目"
        else
            log_err "清理 $SWAP_FSTAB 失败"
            fail=1
        fi
        rm -f "$tmp"
    fi

    ((fail)) && return 1
    return 0
}

# 预览用：即将被清掉的 swap 条目与 fstab 行
_swap_list_all_swaps() {
    local entry type
    while read -r entry type _; do
        [[ -n "$entry" ]] || continue
        [[ "$entry" == "Filename" ]] && continue
        printf '%s\t%s\n' "$entry" "$type"
    done < /proc/swaps
}

_swap_list_fstab_swaps() {
    [[ -r "$SWAP_FSTAB" ]] || return 0
    awk 'NF >= 3 && $3 == "swap" { printf "%d\t%s\n", NR, $0 }' "$SWAP_FSTAB"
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

# 应用后的实际状态。不再让用户自己去敲 free / zramctl —— 这里直接把
# 结果打出来，用户看得到才知道该不该确认。
_swap_show_result() {
    ui_section "内存与 swap"
    if have_cmd free; then
        free -h | sed 's/^/  /'
    else
        awk '/^MemTotal:|^MemAvailable:|^SwapTotal:|^SwapFree:/ { printf "  %-16s %s kB\n", $1, $2 }' /proc/meminfo
    fi

    ui_section "zram 设备"
    if have_cmd zramctl; then
        local out
        out="$(zramctl 2>/dev/null)"
        if [[ -n "$out" ]]; then
            printf '%s\n' "$out" | sed 's/^/  /'
        else
            printf '  %s没有活动的 zram 设备%s\n' "$C_DIM" "$C_RESET"
        fi
    else
        printf '  %s未安装 zramctl%s\n' "$C_DIM" "$C_RESET"
    fi

    local zsize
    if zsize="$(_swap_zram_sysfs /dev/zram0)"; then
        ui_kv "zram0 容量" "$(_swap_human_mb "$zsize")"
    fi

    ui_kv "vm.swappiness" "$(sysctl -n vm.swappiness 2>/dev/null || echo 未知)"
    local comp
    comp="$(sed 's/.*\[\([^]]*\)\].*/\1/' /sys/block/zram0/comp_algorithm 2>/dev/null)"
    [[ -n "$comp" ]] && ui_kv "压缩算法" "$comp"
}

# ------------------------------------------------------------
# 配置渲染 / 写入
# ------------------------------------------------------------
_swap_zram_render() {
    local size_mb="$1"
    printf '# 由 Linux 一键配置脚本生成，请勿手工编辑\n'
    printf '# 生成方式: 「Swap 管理 → 配置 zram」\n'
    printf '#\n'
    printf '# 大小 = 内存 MB − 1（当前为 %s MB）。\n' "$size_mb"
    printf '# zram-size 里的 ram 是 MiB 单位的 MemTotal。\n\n'
    printf '[zram0]\n'
    printf 'zram-size = ram - 1\n'
    # 优先级高于普通 swapfile（-1 到 -2）。本模块会清掉所有磁盘
    # swap，这个值主要是为了将来有人手工加回 swapfile 时 zram 仍然优先。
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
    local -a victims=("$SWAP_ZRAM_CONF" "$SWAP_SYSCTL_CONF" "$SWAP_SYSCTL_LEGACY")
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

    # fstab 整份备份：_swap_clear_all 会移除其中所有 swap 行，
    # 回滚必须原样放回（包括与本模块无关的 swap 分区条目）。
    if [[ -e "$SWAP_FSTAB" ]]; then
        cp -a "$SWAP_FSTAB" "$dir/fstab" 2>/dev/null || return 1
        printf '1\n' >"$dir/fstab_existed"
    else
        printf '0\n' >"$dir/fstab_existed"
    fi

    # 文件形式的 swap：内容不备份（可能有几十 GB），只记清单与大小。
    # 回滚时用 fallocate 重建再 mkswap —— 换出的页本来就无法恢复，
    # 恢复的是「有这块 swap」这件事本身。
    : >"$dir/swapfiles"
    local f sz
    while IFS= read -r f; do
        [[ -n "$f" ]] || continue
        sz="$(stat -c %s "$f" 2>/dev/null)"
        [[ "$sz" =~ ^[0-9]+$ ]] || continue
        printf '%s\t%s\n' "$f" "$sz" >>"$dir/swapfiles"
    done < <(_swap_active_files)

    # 管理路径即使当前没启用、也不在 /proc/swaps 里，只要文件在就记下
    if [[ -e "$SWAP_FILE" ]] && ! grep -qxF "$SWAP_FILE" <(cut -f1 "$dir/swapfiles" 2>/dev/null); then
        sz="$(stat -c %s "$SWAP_FILE" 2>/dev/null)"
        [[ "$sz" =~ ^[0-9]+$ ]] && printf '%s\t%s\n' "$SWAP_FILE" "$sz" >>"$dir/swapfiles"
    fi
    return 0
}

_swap_rollback() {
    local dir="$SWAP_STATE_DIR"

    if [[ ! -d "$dir" ]]; then
        log_warn "找不到现场快照 $dir，无法自动回滚。"
        return 1
    fi

    log_info "正在回滚到变更前的状态..."

    # 1) 停掉 zram，避免与恢复后的 swap 抢占
    local dev
    while IFS= read -r dev; do
        [[ -n "$dev" ]] || continue
        swapoff "$dev" 2>/dev/null || true
    done < <(_swap_zram_devices)

    # 2) 配置文件还原
    files_restore "$dir/conf"

    # 3) fstab 整份放回。原本不存在就删掉，不能留个我们建的文件。
    if [[ -f "$dir/fstab_existed" ]] && [[ "$(cat "$dir/fstab_existed")" == "1" ]]; then
        rm -f "$SWAP_FSTAB"
        cp -a "$dir/fstab" "$SWAP_FSTAB" 2>/dev/null || true
    else
        rm -f "$SWAP_FSTAB"
    fi

    # 4) 重建被删掉的 swapfile，并按原清单重新 swapon
    local path size
    if [[ -f "$dir/swapfiles" ]]; then
        while IFS=$'\t' read -r path size; do
            [[ -n "$path" && -n "$size" ]] || continue
            if [[ ! -e "$path" ]]; then
                if have_cmd fallocate && fallocate -l "$size" "$path" 2>/dev/null; then
                    :
                elif have_cmd dd; then
                    dd if=/dev/zero of="$path" bs=1M count="$((size / 1048576))" 2>/dev/null || true
                fi
                chmod 600 "$path" 2>/dev/null || true
                mkswap "$path" >/dev/null 2>&1 || true
            fi
            if grep -qxF "$path" "$dir/active_swaps" 2>/dev/null; then
                swapon "$path" 2>/dev/null || true
            fi
        done <"$dir/swapfiles"
    fi

    # 5) 非文件形式的 swap（分区、zram）原本启用的，重新启用
    local entry
    while IFS= read -r entry; do
        [[ -n "$entry" ]] || continue
        [[ -e "$entry" ]] || continue
        _swap_is_active "$entry" && continue
        swapon "$entry" 2>/dev/null || true
    done <"$dir/active_swaps" 2>/dev/null

    # 6) 让 zram-generator 按恢复后的配置重建设备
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
        ui_kv "建议 zram" "$(_swap_human_mb "$size")  (内存 ${mem} MB − 1 MB)"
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
    ui_kv "将分配" "$(_swap_human_mb "$size")  (内存 ${mem} MB − 1 MB)"
    ui_kv "优先级" "100（高于磁盘 swapfile）"
    local devs
    devs="$(_swap_zram_devices | tr '\n' ' ')"
    ui_kv "当前 zram" "${devs:-无}"

    # ---- 预览：将清掉的全部 swap ----
    local swap_rows=() fstab_rows=()
    local entry type
    while IFS=$'\t' read -r entry type; do
        [[ -n "$entry" ]] && swap_rows+=("$entry|$type")
    done < <(_swap_list_all_swaps)
    local n text
    while IFS=$'\t' read -r n text; do
        [[ -n "$n" ]] && fstab_rows+=("$n|$text")
    done < <(_swap_list_fstab_swaps)

    ui_section "将关闭并移除的全部 swap（彻底切到 zram）"
    if ((${#swap_rows[@]} == 0)); then
        printf '  %s无%s\n' "$C_DIM" "$C_RESET"
    else
        for entry in "${swap_rows[@]}"; do
            printf '  %s-%s %s（%s）\n' "$C_RED" "$C_RESET" "${entry%%|*}" "${entry#*|}"
        done
        printf '  %s指向普通文件的条目，文件本身也会被删除。%s\n' "$C_DIM" "$C_RESET"
    fi
    # 文件在但没启用（只剩 fstab 条目或上次没删干净）也要列出
    if [[ -e "$SWAP_FILE" ]] && ! printf '%s\n' "${swap_rows[@]+"${swap_rows[@]}"}" | grep -qxF "$SWAP_FILE"; then
        printf '  %s-%s %s（未启用，仅文件存在）\n' "$C_RED" "$C_RESET" "$SWAP_FILE"
    fi

    ui_section "将从 $SWAP_FSTAB 移除的条目"
    if ((${#fstab_rows[@]} == 0)); then
        printf '  %s无%s\n' "$C_DIM" "$C_RESET"
    else
        for entry in "${fstab_rows[@]}"; do
            printf '  %s-%s 第 %s 行: %s\n' "$C_RED" "$C_RESET" "${entry%%|*}" "${entry#*|}"
        done
    fi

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
    # 旧版本用它写 swappiness，与我们的新文件名并存会让取值取决于排序
    if [[ -e "$SWAP_SYSCTL_LEGACY" ]]; then
        found=1
        printf '  %s-%s %s（旧版本文件）\n' "$C_RED" "$C_RESET" "$SWAP_SYSCTL_LEGACY"
    fi
    ((found)) || printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"

    ui_section "将同时设置"
    printf '  %s*%s swappiness = %s（换出到内存盘比换出到磁盘便宜）\n' \
        "$C_GREEN" "$C_RESET" "$SWAP_SWAPPINESS"

    ui_section "不会改动"
    printf '  %s不卸载任何软件包，不动分区表%s\n' "$C_DIM" "$C_RESET"
    printf '  %sswap 分区只 swapoff、不删除分区本身%s\n' "$C_DIM" "$C_RESET"
    printf '\n  %s清理期间到 zram 生效前，系统没有 swap 可用。%s\n' \
        "$C_DIM" "$C_RESET"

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

    # ---- 2. 清掉所有 swap ----
    # 顺序上放在写 zram 配置之前：先腾空，再用新配置建 zram。
    # 中途失败会由看门狗回滚，把 swapfile 与 fstab 条目补回去。
    ui_section "清空所有 swap"
    if ! _swap_clear_all; then
        log_err "清理 swap 未能全部完成，正在回滚..."
        _swap_watchdog_cleanup
        _swap_rollback
        module_end
        return 1
    fi
    log_ok "已清空全部 swap。"

    # ---- 3. 清空并写入配置 ----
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
    # 旧版本的文件一并清掉，避免与新文件并存（快照里已备份，回滚会放回）
    if [[ -e "$SWAP_SYSCTL_LEGACY" ]]; then
        if rm -f "$SWAP_SYSCTL_LEGACY"; then
            log_ok "已移除旧配置文件 $SWAP_SYSCTL_LEGACY"
        else
            log_warn "移除 $SWAP_SYSCTL_LEGACY 失败，请手动删除"
        fi
    fi
    log_ok "已写入 $SWAP_SYSCTL_CONF"

    # ---- 4. 生成并启用设备 ----
    ui_section "生成 zram 设备"
    # generator 在 daemon-reload 时运行，把配置变成 systemd-zram-setup@zram0.service
    systemctl daemon-reload >/dev/null 2>&1 || true
    if ! systemctl start systemd-zram-setup@zram0.service >/dev/null 2>&1; then
        # 设备可能已在运行，start 一个已完成的 oneshot 不算失败
        log_debug "systemd-zram-setup@zram0.service 启动返回非零，继续验证"
    fi
    sysctl --system >/dev/null 2>&1 || true

    # ---- 5. 验证 ----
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

    # ---- 6. 确认 ----
    _swap_show_result
    ui_section "确认"
    printf '\n'
    log_warn "以上为应用后的实际状态，核对无误后确认。"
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


menu_swap() {
    local items=(
        "状态查看"
        "配置 zram"
    )
    local fns=(swap_status swap_zram_enable)
    run_submenu "Swap 管理" items fns
}

register_module "swap" "交换空间" "menu_swap" "zram"
