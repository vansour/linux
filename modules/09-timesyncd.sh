#!/usr/bin/env bash
# ============================================================
# 模块: systemd-timesyncd
# id: timesyncd
#
# 把系统切换到 systemd-timesyncd 做时间同步。
#
# 三件事：
#   1. 固定上游为 Cloudflare 与 Google 的 NTP 域名，只写域名
#   2. 识别并卸载会抢 123 端口的校时服务（chrony / ntpd / ntpsec /
#      openntpd / ntpdate），它们与 timesyncd 是同一角色的替代品
#   3. 清掉本工具旧模块写过的 timesyncd drop-in，避免两份配置并存
#
# 安全模型与 07/08 一致：快照 → 看门狗 → 验证 → 卸载 → 复验 → 确认。
# 但这里失败代价低得多：校时失败不影响现有网络与解析，系统时间也不会
# 被改坏（timesyncd 只做缓慢调整，不会大步跳）。所以验证只要求
# 「服务在跑 + NTP 开关为开 + 配置已生效」，首次同步能否完成只作提示，
# 不因为它慢就回滚。
# ============================================================

TSYNC_MAIN_CONF="${TSYNC_MAIN_CONF:-/etc/systemd/timesyncd.conf}"
TSYNC_DROPIN_DIR="${TSYNC_DROPIN_DIR:-/etc/systemd/timesyncd.conf.d}"
TSYNC_OUR_DROPIN="${TSYNC_OUR_DROPIN:-$TSYNC_DROPIN_DIR/99-vansour.conf}"
TSYNC_STATE_DIR="${TSYNC_STATE_DIR:-/run/vansour-timesyncd}"
TSYNC_WATCHDOG_UNIT="${TSYNC_WATCHDOG_UNIT:-vansour-timesyncd-rollback}"
TSYNC_WATCHDOG_DELAY="${TSYNC_WATCHDOG_DELAY:-120}"
TSYNC_WAIT_SYNC="${TSYNC_WAIT_SYNC:-15}"

# 固定上游：只写域名，不写 IP。域名由 timesyncd 自己解析，
# 解析走的是系统当前 DNS，所以不需要在这里区分 IPv4 / IPv6。
TSYNC_SERVERS=(time.cloudflare.com time.google.com)

# 会与 timesyncd 抢 123 端口的校时服务。单元名 -> 各发行版的包名。
TSYNC_CONFLICT_UNITS=(chrony chronyd ntpd ntpsec openntpd ntpdate)
TSYNC_CONFLICT_PKGS_DEB=(chrony ntp ntpsec openntpd ntpdate)
TSYNC_CONFLICT_PKGS_RHEL=(chrony ntp ntpsec openntpd ntpdate)

# 卸载预览里出现这些就整体中止 —— 与校时无关，丢了会伤系统。
TSYNC_PURGE_FORBIDDEN=(systemd openssh-server linux-image grub initramfs-tools)

# ============================================================
# 探测
# ============================================================
_tsync_have_systemd() {
    [[ -d /run/systemd/system ]] && have_cmd systemctl && have_cmd timedatectl
}

_tsync_unit_installed() {
    local u="$1" d
    for d in /etc/systemd/system /run/systemd/system \
             /usr/lib/systemd/system /lib/systemd/system; do
        [[ -f "$d/$u.service" ]] && return 0
    done
    return 1
}

_tsync_installed() {
    _tsync_unit_installed systemd-timesyncd
}

# 只查服务状态。timedatectl show 实测不会经 D-Bus 拉起服务
# （与 resolvectl 不同），但 show-timesync 会，所以它只在服务已运行时用。
_tsync_active() {
    have_cmd systemctl || return 1
    systemctl is-active --quiet systemd-timesyncd 2>/dev/null
}

# 取 timedatectl 属性，取不到返回非 0。
# --value 是 systemd 230 之后才有的，老版本退回解析 Prop=值。
_tsync_td_get() {
    local prop="$1" out
    _tsync_have_systemd || return 1
    if out="$(timedatectl show -p "$prop" --value 2>/dev/null)"; then
        printf '%s' "$out"
        return 0
    fi
    out="$(timedatectl show -p "$prop" 2>/dev/null)" || return 1
    printf '%s' "${out#*=}"
}

_tsync_ntp_enabled() {
    [[ "$(_tsync_td_get NTP)" == "yes" ]]
}

# 当前在跟谁同步。服务没在跑就返回空 —— 调用 show-timesync 会触发
# D-Bus 激活，把用户手动停掉的服务拉起来（06 模块里踩过）。
_tsync_current_server() {
    local srv=''
    _tsync_active || return 0
    have_cmd timeout || return 0
    srv="$(timeout 3 timedatectl show-timesync --property=ServerName --value 2>/dev/null)" || return 0
    printf '%s' "$srv"
}

# 本工具配置的服务器（不含主配置里的 NTP=）。
_tsync_ours() {
    [[ -r "$TSYNC_OUR_DROPIN" ]] || return 0
    grep -E '^[[:space:]]*NTP=' "$TSYNC_OUR_DROPIN" 2>/dev/null \
        | tail -n1 | cut -d= -f2-
}

# 123 端口上不是 timesyncd 自己的监听者。
_tsync_port123_holders() {
    have_cmd ss || return 0
    ss -Hlnup 'sport = :123' 2>/dev/null \
        | grep -v 'systemd-timesyn' \
        | awk '{ for (i = 1; i <= NF; i++) if ($i ~ /^users:/) { print $i; break } }' \
        | sed 's/users:(("//; s/".*//' \
        | sort -u
}

# ============================================================
# 冲突探测
# ============================================================
_tsync_conflict_units() {
    local u
    for u in "${TSYNC_CONFLICT_UNITS[@]}"; do
        _tsync_unit_installed "$u" && printf '%s\n' "$u"
    done
}

_tsync_pkg_installed() {
    case "$DISTRO_FAMILY" in
        debian) dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'install ok installed' ;;
        rhel)   rpm -q "$1" >/dev/null 2>&1 ;;
        *)      return 1 ;;
    esac
}

_tsync_conflict_pkgs() {
    local list_name=""
    case "$DISTRO_FAMILY" in
        debian) list_name="TSYNC_CONFLICT_PKGS_DEB" ;;
        rhel)   list_name="TSYNC_CONFLICT_PKGS_RHEL" ;;
        *)      return 0 ;;
    esac
    local -n _tp="$list_name"
    local p
    for p in "${_tp[@]}"; do
        _tsync_pkg_installed "$p" && printf '%s\n' "$p"
    done
}

# 卸载模拟。输出每行一个包名，与 07/08 的实现保持同一套解析。
_tsync_remove_simulate() {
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
        *) printf '%s\n' "$@" ;;
    esac
}

_tsync_purge_guard() {
    local removal="$1" line bad tok
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        for tok in $line; do
            tok="${tok%%:*}"
            for bad in "${TSYNC_PURGE_FORBIDDEN[@]}"; do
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
_tsync_snapshot() {
    local dir="$TSYNC_STATE_DIR" u state

    rm -rf "$dir"
    mkdir -p "$dir" || return 1

    # 主配置与 drop-in 目录下的全部文件。启用时两者都会被删掉换成本
    # 工具的一份，所以回滚必须把这些原样放回 —— 包括别的工具写的 drop-in。
    # 主配置与我们自己的目标文件必须无条件列入（即使还不存在）——
    # 回滚要负责把它们删掉，只记「当时存在的文件」会漏掉我们新建的那份。
    local -a victims=("$TSYNC_MAIN_CONF" "$TSYNC_OUR_DROPIN")
    local f
    shopt -s nullglob
    for f in "$TSYNC_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        [[ "$f" == "$TSYNC_OUR_DROPIN" ]] && continue
        victims+=("$f")
    done
    shopt -u nullglob
    files_snapshot "$dir/conf" "${victims[@]}" || return 1

    # 服务与 NTP 开关的原始状态
    state="$(systemctl is-enabled systemd-timesyncd 2>/dev/null || true)"
    printf '%s\n' "${state:-disabled}" >"$dir/was_enabled"
    if _tsync_active; then printf '1\n' >"$dir/was_active"; else printf '0\n' >"$dir/was_active"; fi
    printf '%s\n' "$(_tsync_td_get NTP || echo unknown)" >"$dir/ntp_was_enabled"

    # 冲突单元状态
    : >"$dir/units"
    for u in "${TSYNC_CONFLICT_UNITS[@]}"; do
        state="$(systemctl is-enabled "$u.service" 2>/dev/null || true)"
        printf '%s %s\n' "$u" "${state:-not-found}" >>"$dir/units"
    done

    _tsync_snapshot_pkgs >"$dir/packages"
    return 0
}

# 要记的包 = 冲突包 + 模拟卸载会连带删掉的包，输出 pkg=version。
_tsync_snapshot_pkgs() {
    local pkgs=() names=() p
    while IFS= read -r p; do
        [[ -n "$p" ]] && pkgs+=("$p")
    done < <(_tsync_conflict_pkgs)
    ((${#pkgs[@]})) || return 0

    while IFS= read -r p; do
        [[ -n "$p" ]] && names+=("$p")
    done < <(
        printf '%s\n' "${pkgs[@]}"
        _tsync_remove_simulate "${pkgs[@]}" \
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

# 回滚。先恢复配置与 NTP 开关，再重装软件包并恢复单元状态 ——
# 校时失败不致命，顺序上反倒应该优先让原管理器恢复工作。
_tsync_rollback() {
    local dir="$TSYNC_STATE_DIR"
    local u state spec
    local specs=() names=()

    if [[ ! -d "$dir" ]]; then
        log_warn "找不到现场快照 $dir，无法自动回滚。"
        return 1
    fi

    log_info "正在回滚到迁移前的状态..."

    # 1) 主配置与 drop-in 全部还原（原本没有的会被删掉）
    files_restore "$dir/conf"

    # 2) 重装软件包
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

    # 3) 恢复冲突单元
    while read -r u state; do
        [[ -n "$u" ]] || continue
        [[ "$state" == "not-found" ]] && continue
        systemctl unmask "$u.service" >/dev/null 2>&1 || true
        case "$state" in
            enabled)
                systemctl enable "$u.service" >/dev/null 2>&1 || true
                systemctl start "$u.service" >/dev/null 2>&1 || true
                ;;
            masked) systemctl mask "$u.service" >/dev/null 2>&1 || true ;;
            *)      systemctl disable "$u.service" >/dev/null 2>&1 || true ;;
        esac
    done <"$dir/units" 2>/dev/null

    # 4) timesyncd 的服务状态与 NTP 开关
    if [[ -f "$dir/was_enabled" ]]; then
        case "$(cat "$dir/was_enabled")" in
            enabled) systemctl enable systemd-timesyncd >/dev/null 2>&1 || true ;;
            masked)  systemctl mask systemd-timesyncd >/dev/null 2>&1 || true ;;
            *)       systemctl disable systemd-timesyncd >/dev/null 2>&1 || true ;;
        esac
    fi
    if [[ -f "$dir/was_active" ]] && [[ "$(cat "$dir/was_active")" == "0" ]]; then
        systemctl stop systemd-timesyncd >/dev/null 2>&1 || true
    else
        systemctl restart systemd-timesyncd >/dev/null 2>&1 || true
    fi
    if [[ -f "$dir/ntp_was_enabled" ]]; then
        case "$(cat "$dir/ntp_was_enabled")" in
            yes) timedatectl set-ntp true  >/dev/null 2>&1 || true ;;
            no)  timedatectl set-ntp false >/dev/null 2>&1 || true ;;
        esac
    fi

    rm -rf "$dir"
    log_ok "回滚完成。"
    return 0
}

# ============================================================
# 看门狗（与 07/08 同一套做法）
# ============================================================
_tsync_watchdog_arm() {
    local script="$TSYNC_STATE_DIR/rollback.sh"
    mkdir -p "$TSYNC_STATE_DIR" || return 1

    {
        printf '#!/usr/bin/env bash\nset -uo pipefail\n'
        declare -f have_cmd log_info log_warn log_ok log_err log_debug \
                    _tsync_active _tsync_rollback _tsync_td_get \
                    files_restore _ts _log_write _log_rotate
        # 脚本带 set -u：每个被引用的变量都必须有确定的值，少一个就当场退出。
        printf 'TSYNC_STATE_DIR=%q\n' "$TSYNC_STATE_DIR"
        printf 'TSYNC_MAIN_CONF=%q\n' "$TSYNC_MAIN_CONF"
        printf 'TSYNC_DROPIN_DIR=%q\n' "$TSYNC_DROPIN_DIR"
        printf 'TSYNC_OUR_DROPIN=%q\n' "$TSYNC_OUR_DROPIN"
        printf 'DISTRO_FAMILY=%q\n' "${DISTRO_FAMILY:-unknown}"
        printf 'C_RESET=%q C_GREEN=%q C_YELLOW=%q C_BRED=%q C_CYAN=%q C_DIM=%q\n' \
            "${C_RESET:-}" "${C_GREEN:-}" "${C_YELLOW:-}" "${C_BRED:-}" "${C_CYAN:-}" "${C_DIM:-}"
        printf 'LOG_LEVEL=%q LOG_MAX_BYTES=%q LOG_FILE=%q\n' \
            "${LOG_LEVEL:-info}" "${LOG_MAX_BYTES:-1048576}" "${LOG_FILE:-/var/log/linux-toolkit.log}"
        printf '\n'
        printf 'if [[ -e %q ]]; then\n' "$TSYNC_STATE_DIR/confirmed"
        printf '  echo "已确认校时正常，跳过回滚"\n'
        printf 'else\n'
        printf '  echo "未在时限内确认，开始自动回滚"\n'
        printf '  _tsync_rollback\n'
        printf 'fi\n'
        printf 'rm -rf %q\n' "$TSYNC_STATE_DIR"
    } >"$script" || return 1
    chmod +x "$script" || return 1

    have_cmd systemctl || return 1
    systemctl reset-failed "$TSYNC_WATCHDOG_UNIT.timer" "$TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    systemd-run --unit="$TSYNC_WATCHDOG_UNIT" --on-active="$TSYNC_WATCHDOG_DELAY" \
        --description="timesyncd 迁移看门狗（超时自动回滚）" \
        /bin/bash "$script" >/dev/null 2>&1 || {
        log_err "无法启动看门狗（systemd-run 失败）。"
        return 1
    }
    log_ok "看门狗已启动：${TSYNC_WATCHDOG_DELAY} 秒内未确认则自动回滚。"
    return 0
}

_tsync_watchdog_confirm() {
    mkdir -p "$TSYNC_STATE_DIR" && : >"$TSYNC_STATE_DIR/confirmed" || return 1
    systemctl stop "$TSYNC_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$TSYNC_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$TSYNC_WATCHDOG_UNIT.timer" "$TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    return 0
}

_tsync_watchdog_cleanup() {
    systemctl stop "$TSYNC_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$TSYNC_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$TSYNC_WATCHDOG_UNIT.timer" "$TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    rm -rf "$TSYNC_STATE_DIR"
    return 0
}

# ============================================================
# 写入 / 验证
# ============================================================
# 写 drop-in。空 NTP= 是必需的：NTP= 在 systemd 里是追加语义，
# 不先清空的话主配置里原有的地址会并进来、被优先尝试。
# FallbackNTP 留空，避免服务器都不通时退回编译进二进制的 pool.ntp.org，
# 与「固定 Cloudflare + Google」相悖。
_tsync_write_dropin() {
    local tmp servers="$*"
    mkdir -p "$TSYNC_DROPIN_DIR" || return 1
    tmp="$(mktemp)" || return 1
    {
        printf '# 由 Linux 一键配置脚本生成，请勿手工编辑\n'
        printf '# 生成方式: 「systemd-timesyncd → 启用 systemd-timesyncd」\n'
        printf '[Time]\n'
        printf 'NTP=\n'
        printf 'NTP=%s\n' "$servers"
        printf 'FallbackNTP=\n'
    } >"$tmp" || { rm -f "$tmp"; return 1; }
    install -m 0644 "$tmp" "$TSYNC_OUR_DROPIN" || { rm -f "$tmp"; return 1; }
    rm -f "$tmp"
    return 0
}

# 写完后验证。
#   服务在跑、NTP 开关为开、drop-in 里确实是我们要的服务器。
# 首次同步是否完成只作提示：它依赖出站 UDP 123，慢或不通都不代表
# 配置失败，更不该因此回滚 —— 回滚反而会把用户的原管理器卸了又装。
_tsync_verify() {
    _tsync_active || { printf 'systemd-timesyncd 没有在运行'; return 1; }
    _tsync_ntp_enabled || { printf 'NTP 自动校时开关未打开'; return 1; }

    local s
    for s in "${TSYNC_SERVERS[@]}"; do
        grep -qF -- "$s" "$TSYNC_OUR_DROPIN" 2>/dev/null \
            || { printf '%s 里没有 %s' "$TSYNC_OUR_DROPIN" "$s"; return 1; }
    done
    return 0
}

# 等首次同步，只用于展示结果。
_tsync_wait_sync() {
    local i
    ((TSYNC_WAIT_SYNC > 0)) || return 1
    for ((i = 0; i < TSYNC_WAIT_SYNC; i++)); do
        [[ "$(_tsync_td_get NTPSynchronized)" == "yes" ]] && { printf '\n'; return 0; }
        printf '.'
        sleep 1
    done
    printf '\n'
    return 1
}

# ============================================================
# 界面
# ============================================================
timesyncd_status() {
    ui_section "服务"
    if _tsync_installed; then
        if _tsync_active; then
            ui_kv "systemd-timesyncd" "运行中"
        else
            ui_kv "systemd-timesyncd" "已安装，未运行"
        fi
    else
        ui_kv "systemd-timesyncd" "未安装"
    fi
    if _tsync_have_systemd; then
        ui_kv "开机自启" "$(systemctl is-enabled systemd-timesyncd 2>/dev/null || echo 未知)"
        ui_kv "NTP 已启用" "$(_tsync_td_get NTP)"
        ui_kv "已同步" "$(_tsync_td_get NTPSynchronized)"
    else
        ui_kv "systemd" "未运行"
    fi

    ui_section "上游（本工具配置）"
    local ours
    ours="$(_tsync_ours)"
    if [[ -n "${ours// /}" ]]; then
        ui_kv "服务器" "${ours}"
    else
        ui_kv "服务器" "本工具未配置（启用后写死 Cloudflare + Google）"
    fi
    local cur
    cur="$(_tsync_current_server)"
    [[ -n "$cur" ]] && ui_kv "正在使用" "$cur"

    ui_section "当前时间"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"

    ui_section "冲突的校时服务"
    local found=0 u holders
    while IFS= read -r u; do
        [[ -n "$u" ]] || continue
        found=1
        printf '  %s!%s %s（%s）\n' "$C_YELLOW" "$C_RESET" "$u" \
            "$(systemctl is-active "$u.service" 2>/dev/null || echo unknown)"
    done < <(_tsync_conflict_units)
    holders="$(_tsync_port123_holders)"
    if [[ -n "$holders" ]]; then
        found=1
        printf '  %s!%s 123 端口被占用: %s\n' "$C_YELLOW" "$C_RESET" "$(printf '%s' "$holders" | tr '\n' ' ')"
    fi
    ((found)) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    ui_section "启用时将被清空的配置"
    local found_conf=0 f
    if [[ -e "$TSYNC_MAIN_CONF" ]]; then
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$TSYNC_MAIN_CONF"
    fi
    shopt -s nullglob
    for f in "$TSYNC_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
    done
    shopt -u nullglob
    ((found_conf)) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    module_end
}

# ------------------------------------------------------------
# 启用
# ------------------------------------------------------------
timesyncd_enable() {
    require_root

    if ! _tsync_have_systemd; then
        module_begin "启用 systemd-timesyncd"
        log_err "当前系统没有运行 systemd，无法使用 systemd-timesyncd。"
        log_info "非 systemd 系统请用 chrony / openntpd 这类独立校时服务。"
        module_end
        return 1
    fi

    module_begin "启用 systemd-timesyncd"

    # 已经是目标状态就不折腾 —— 尤其不要因为「再跑一次」重启校时服务
    if _tsync_active && _tsync_ntp_enabled && [[ -e "$TSYNC_OUR_DROPIN" ]] \
       && [[ ! -e "$TSYNC_MAIN_CONF" ]] \
       && [[ "$(_tsync_ours)" == "${TSYNC_SERVERS[*]}" ]]; then
        log_info "systemd-timesyncd 已在运行，NTP 已启用，服务器已固定为 ${TSYNC_SERVERS[*]}。"
        log_info "无需重复启用。"
        module_end
        return 0
    fi

    # ---- 冲突 ----
    local units=() pkgs=() u
    while IFS= read -r u; do [[ -n "$u" ]] && units+=("$u"); done < <(_tsync_conflict_units)
    local p
    while IFS= read -r p; do [[ -n "$p" ]] && pkgs+=("$p"); done < <(_tsync_conflict_pkgs)

    local removal=''
    if ((${#pkgs[@]})); then
        removal="$(_tsync_remove_simulate "${pkgs[@]}")"
        local bad
        if ! bad="$(_tsync_purge_guard "$removal")"; then
            log_err "卸载预览里包含关键包「$bad」，已中止，未做任何修改。"
            printf '%s\n' "$removal" | sed 's/^/    /'
            module_end
            return 1
        fi
    fi

    local holders
    holders="$(_tsync_port123_holders)"
    if [[ -n "$holders" ]]; then
        log_warn "123 端口被这些程序占用: $(printf '%s' "$holders" | tr '\n' ' ')"
    fi

    # ---- 预览 ----
    module_begin "启用 systemd-timesyncd · 确认"
    ui_section "当前状态"
    ui_kv "服务" "$(_tsync_active && echo 运行中 || echo 未运行)"
    ui_kv "NTP 已启用" "$(_tsync_td_get NTP)"
    ui_kv "已同步" "$(_tsync_td_get NTPSynchronized)"

    ui_section "将写入的上游（固定）"
    local s
    for s in "${TSYNC_SERVERS[@]}"; do
        printf '  %s%s%s\n' "$C_BCYAN" "$s" "$C_RESET"
    done
    ui_kv "文件" "$TSYNC_OUR_DROPIN"

    ui_section "将删除的配置（全新部署）"
    local found_conf=0 f
    if [[ -e "$TSYNC_MAIN_CONF" ]]; then
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$TSYNC_MAIN_CONF"
    fi
    shopt -s nullglob
    for f in "$TSYNC_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
    done
    shopt -u nullglob
    ((found_conf)) || printf '  %s(无)%s\n' "$C_DIM" "$C_RESET"
    printf '  %s原有的服务器设置不会保留，全部换成下面这两台%s\n' "$C_DIM" "$C_RESET"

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

    ui_section "将执行"
    printf '  1. 写入固定服务器到 %s\n' "$TSYNC_OUR_DROPIN"
    printf '  2. 启用并启动 systemd-timesyncd\n'
    printf '  3. 打开 NTP 自动校时开关（timedatectl set-ntp true）\n'
    printf '  4. 验证服务与开关，失败自动回滚\n'

    ui_section "不会改动"
    printf '  %s不修改时区、不修改系统时间、不动硬件时钟%s\n' "$C_DIM" "$C_RESET"
    printf '  %s不卸载任何与校时无关的软件包%s\n' "$C_DIM" "$C_RESET"
    printf '\n  %s首次同步需要出站 UDP 123；被挡时不影响配置生效。%s\n' \
        "$C_DIM" "$C_RESET"

    printf '\n'
    if ! confirm "确认启用?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 快照 + 看门狗 ----
    module_begin "启用 systemd-timesyncd · 执行"
    if ! _tsync_snapshot; then
        log_err "无法保存现场快照，为安全起见不做任何修改。"
        module_end
        return 1
    fi
    log_ok "现场已保存到 $TSYNC_STATE_DIR"

    if ! _tsync_watchdog_arm; then
        log_err "无法启动自动回滚看门狗，为避免失联不做任何修改。"
        _tsync_watchdog_cleanup
        module_end
        return 1
    fi

    # ---- 1. 安装（如果需要）----
    if ! _tsync_installed; then
        ui_section "安装 systemd-timesyncd"
        pkg_refresh >/dev/null 2>&1 || true
        case "$DISTRO_FAMILY" in
            debian) pkg_install systemd-timesyncd || true ;;
            rhel)   pkg_install systemd-timesyncd || true ;;
            *)      log_warn "当前发行版不支持自动安装，请手动安装 systemd-timesyncd。" ;;
        esac
        if ! _tsync_installed; then
            log_err "未找到 systemd-timesyncd 服务单元，无法继续，正在回滚..."
            _tsync_watchdog_cleanup
            _tsync_rollback
            module_end
            return 1
        fi
        log_ok "已安装 systemd-timesyncd"
    fi

    # ---- 2. 清空原有配置，再写我们那一份 ----
    # 全新部署语义：主配置与 drop-in 目录下的所有文件都删掉，只留
    # $TSYNC_OUR_DROPIN。留着主配置是没有意义的 —— NTP= 是追加语义，
    # 主配置里的地址会并进来被优先尝试，等于「写死了又没写死」。
    ui_section "清空并写入配置"
    rm -f "$TSYNC_MAIN_CONF" 2>/dev/null || true
    files_clear_dir "$TSYNC_DROPIN_DIR"
    log_ok "已清空 $TSYNC_MAIN_CONF 与 $TSYNC_DROPIN_DIR"

    if ! _tsync_write_dropin "${TSYNC_SERVERS[@]}"; then
        log_err "写入 $TSYNC_OUR_DROPIN 失败，正在回滚..."
        _tsync_watchdog_cleanup
        _tsync_rollback
        module_end
        return 1
    fi
    log_ok "已写入服务器: ${TSYNC_SERVERS[*]}"

    # ---- 3. 启动服务 + 打开 NTP ----
    ui_section "启动服务"
    systemctl enable systemd-timesyncd >/dev/null 2>&1 || true
    # 用 enable + restart，不用 enable --now：包安装过程可能已把服务拉起，
    # --now 对已在跑的服务不会重启，刚写的 drop-in 就加载不进去。
    if ! systemctl restart systemd-timesyncd 2>/dev/null; then
        log_err "启动 systemd-timesyncd 失败，正在回滚..."
        _tsync_watchdog_cleanup
        _tsync_rollback
        module_end
        return 1
    fi

    # timedated 会把「系统里有哪些校时服务」缓存起来，刚装好的包它不知道，
    # 于是 set-ntp 直接返回 "NTP not supported"。重启 timedated 让它重扫。
    if [[ "$(_tsync_td_get NTP)" != "yes" ]]; then
        systemctl restart systemd-timedated >/dev/null 2>&1 || true
    fi
    if ! timedatectl set-ntp true 2>/dev/null; then
        log_warn "timedatectl set-ntp 失败，改用直接启用服务..."
        if ! systemctl enable --now systemd-timesyncd >/dev/null 2>&1; then
            log_err "启用校时失败，正在回滚..."
            _tsync_watchdog_cleanup
            _tsync_rollback
            module_end
            return 1
        fi
    fi

    # ---- 4. 验证 ----
    ui_section "验证"
    local i
    for ((i = 0; i < 20; i++)); do
        _tsync_ntp_enabled && break
        sleep 0.5
    done

    local why=''
    if ! why="$(_tsync_verify)"; then
        log_err "验证未通过（$why），正在回滚..."
        _tsync_watchdog_cleanup
        _tsync_rollback
        module_end
        return 1
    fi
    log_ok "配置已生效，服务器固定为 ${TSYNC_SERVERS[*]}。"

    printf '\n  %s等待首次同步（最多 %s 秒）' "$C_DIM" "$TSYNC_WAIT_SYNC"
    if _tsync_wait_sync; then
        log_ok "系统时钟已同步。"
    else
        log_warn "等待 ${TSYNC_WAIT_SYNC} 秒仍未同步，这不代表配置失败。"
        log_info "常见原因: 出站 UDP 123 被挡、网络不通、或首次同步尚未完成。"
    fi

    # ---- 5. 卸载冲突服务 ----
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
                        || { log_err "卸载失败，正在回滚..."; _tsync_watchdog_cleanup; _tsync_rollback; module_end; return 1; }
                    ;;
                rhel)
                    dnf remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                        || { log_err "卸载失败，正在回滚..."; _tsync_watchdog_cleanup; _tsync_rollback; module_end; return 1; }
                    ;;
                *)
                    log_warn "当前发行版不支持自动卸载，请手动移除: ${pkgs[*]}"
                    ;;
            esac
            log_ok "已卸载: ${pkgs[*]}"
        fi

        # 卸载可能把刚验证过的服务弄坏，必须再验一次
        local post=''
        if ! post="$(_tsync_verify)"; then
            log_err "卸载冲突服务后验证失败（$post），正在回滚..."
            _tsync_watchdog_cleanup
            _tsync_rollback
            module_end
            return 1
        fi
        log_ok "卸载后复验通过。"
    fi

    # ---- 6. 确认 ----
    ui_section "确认校时"
    printf '\n'
    log_warn "请确认: timedatectl（看 NTP service: active / System clock synchronized: yes）。"
    log_warn "若 ${TSYNC_WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚。"
    printf '\n'
    if confirm "校时是否正常？" y; then
        _tsync_watchdog_confirm
        _tsync_watchdog_cleanup
        log_ok "已确认，看门狗已撤销。"
    else
        log_info "正在立即回滚（不等看门狗）..."
        _tsync_watchdog_cleanup
        _tsync_rollback
        module_end
        return 1
    fi

    ui_section "完成"
    ui_kv "服务器" "${TSYNC_SERVERS[*]}"
    ui_kv "配置" "$TSYNC_OUR_DROPIN"
    ui_kv "NTP 已启用" "$(_tsync_td_get NTP)"
    ui_kv "已同步" "$(_tsync_td_get NTPSynchronized)"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    module_end
}

menu_timesyncd() {
    local items=(
        "状态查看|服务 / NTP 开关 / 当前服务器 / 冲突校时服务"
        "启用 systemd-timesyncd|固定 Cloudflare + Google，带自动回滚"
    )
    local fns=(timesyncd_status timesyncd_enable)
    run_submenu "systemd-timesyncd" items fns
}

register_module "timesyncd" "systemd-timesyncd" "menu_timesyncd" "启用 systemd-timesyncd"
