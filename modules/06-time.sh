#!/usr/bin/env bash
# ============================================================
# 模块: 时间时区
# id: time
#
# 两件事：把系统时区设对（改的是「怎么看时间」），把系统时钟校准
# （改的是「时间本身」）。
#
# 时区：验证 → 预览 → 快照 → 原子替换 → 验证 → 失败回滚。
# NTP：只支持 systemd-timesyncd，上游固定为 Cloudflare + Google 的域名。
#      chrony / ntpd / ntpsec / openntpd / ntpdate 视为冲突服务，
#      启用时停止并卸载；配置按全新部署语义处理（删主配置与全部 drop-in
#      后重新写入），全程挂看门狗，超时未确认自动回滚。
#
# 只动 /etc/localtime 与 /etc/timezone 两个文件；硬件时钟与 /etc/adjtime
# 一律不碰（唯一例外是下面 _time_rtc_is_local 命中时，会先把后果讲清楚）。
#
# 时区名必须先验证通过才允许写入。这不是洁癖：TZ 指向坏文件时 date 不会
# 报错，而是静默按 UTC 走 —— 等于悄悄把系统时间搞错，比报错难查得多。
# ============================================================

TIME_LOCALTIME="${TIME_LOCALTIME:-/etc/localtime}"
TIME_TZFILE="${TIME_TZFILE:-/etc/timezone}"
TIME_ZONEINFO="${TIME_ZONEINFO:-/usr/share/zoneinfo}"
TIME_SYNC_WAIT="${TIME_SYNC_WAIT:-15}"      # 等首次同步的上限（秒）

# ============================================================
# 探测
# ============================================================

# timedatectl 装了不等于能用：非 systemd 的系统上它照样装得上，
# 一跑就报 "System has not been booted with systemd as init system"。
# 所以不能用 have_cmd 判断，要真跑一次 —— 见 _time_td_get。
_time_have_systemd() {
    [[ -d /run/systemd/system ]] && have_cmd timedatectl
}

# 取 timedatectl 属性，取不到返回非 0。
# --value 是 systemd 230 之后才有的，老版本退回解析 "Prop=值"。
_time_td_get() {
    local prop="$1" out
    _time_have_systemd || return 1
    if out="$(timedatectl show -p "$prop" --value 2>/dev/null)"; then
        printf '%s' "$out"
        return 0
    fi
    out="$(timedatectl show -p "$prop" 2>/dev/null)" || return 1
    printf '%s' "${out#*=}"
}

# /etc/localtime 的形态：symlink | copy | missing
_time_localtime_kind() {
    if [[ -L "$TIME_LOCALTIME" ]]; then
        printf 'symlink'
    elif [[ -f "$TIME_LOCALTIME" ]]; then
        printf 'copy'
    else
        printf 'missing'
    fi
}

# /etc/localtime 是不是挂进来的（-v /etc/localtime:/etc/localtime:ro 很常见）。
# 有挂载行就说明容器里改它等于改宿主机，且重建即失效。
# 没命中要返回非 0 —— awk 无匹配时是「空输出 + 退出码 0」，
# 光看退出码会把「不是挂载点」误判成挂载点。
_time_localtime_mountinfo() {
    local line=''
    [[ -r /proc/self/mountinfo ]] || return 1
    line="$(awk -v p="$TIME_LOCALTIME" '$5 == p { print $0; exit }' /proc/self/mountinfo)"
    [[ -n "$line" ]] || return 1
    printf '%s' "$line"
}

# 当前时区名。取不到返回非 0（输出为空）。
#
# 三条独立来源依次尝试，任何一条能用就返回：
#   timedatectl   —— systemd 下最权威，且它自己已按 verify_timezone 校过
#   /etc/localtime 符号链接
#   /etc/timezone —— Debian 系的老式纯文本记录，可能是陈旧的
#
# 注意 timedatectl 在 /etc/localtime 是「普通文件副本」时输出空串
# （它内部 readlink 拿不到名字，没有扫描 zoneinfo 的兜底），
# 所以不能因为它返回空就断定没有时区。
_time_tz_current() {
    local tz='' target

    if _time_have_systemd; then
        tz="$(_time_td_get Timezone)"
        [[ -n "$tz" ]] && { printf '%s' "$tz"; return 0; }
    fi

    if [[ -L "$TIME_LOCALTIME" ]]; then
        # 先 readlink（不解析）拿到原始目标：readlink -f 在副本文件上会
        # 原样吐出 /etc/localtime，拿它当名字来源是错的
        target="$(readlink "$TIME_LOCALTIME" 2>/dev/null)"
        case "$target" in
            "${TIME_ZONEINFO}/"*) printf '%s' "${target#"${TIME_ZONEINFO}/"}"; return 0 ;;
            "../usr/share/zoneinfo/"*) printf '%s' "${target#../usr/share/zoneinfo/}"; return 0 ;;
        esac
    fi

    if [[ -r "$TIME_TZFILE" ]]; then
        tz="$(head -n1 "$TIME_TZFILE" 2>/dev/null | tr -d '[:space:]')"
        [[ -n "$tz" ]] && { printf '%s' "$tz"; return 0; }
    fi

    return 1
}

# 名字是从哪来的 —— 状态页要分开显示各来源，不能揉成一行。
# 各来源不一致时，合并显示正是误诊的根源。
_time_tz_source_label() {
    if _time_have_systemd && [[ -n "$(_time_td_get Timezone)" ]]; then
        printf 'timedatectl（systemd 管理）'
        return 0
    fi
    case "$(_time_localtime_kind)" in
        symlink) printf '%s 符号链接' "$TIME_LOCALTIME" ;;
        copy)    printf '%s 普通文件（时区副本，读不出名字）' "$TIME_LOCALTIME" ;;
        *)       printf '未知' ;;
    esac
}

# ============================================================
# 校验
#
# 四道门，任一不过即拒。前三道对应用户输入的错误类型，
# 第四道挡住「存在但内容不是时区」的文件。
# ============================================================

# 头四字节是不是 TZif（tzfile 的魔数）。
# zoneinfo 顶层躺着 leapseconds 这类纯文本文件，光看存在性会放它过去。
#
# 用 read -n 4 而不是 head -c 4：后者每个文件 fork 一次，浏览全部时区时
# 要校验四百多个文件，实测 1.3 秒，进菜单前会明显卡一下；read 是内建，
# 同样这批文件 0.016 秒。两者对真实/伪造 tzfile 的判定完全一致。
_time_tz_is_tzfile() {
    local magic=''
    IFS= read -r -n 4 magic <"$1" 2>/dev/null
    [[ "$magic" == "TZif" ]]
}

_time_tz_valid() {
    local tz="$1" f

    [[ -n "$tz" ]] || return 1

    # 门 1：字符集与分段。与 systemd verify_timezone() 的字符集一致
    # （多一个 -），保证我们放行的名字 timedatectl 也一定认。
    # 禁掉 '.' 是关键：既堵死 ../../etc/passwd 这类穿越，又顺带排除
    # zoneinfo 下的 zone.tab / tzdata.zi 等元数据 —— 实测真实时区名
    # 没有一个是带点的。
    [[ "$tz" =~ ^[A-Za-z0-9_+-]+(/[A-Za-z0-9_+-]+)*$ ]] || return 1

    # 门 2：已知的陷阱名，逐个挡住（这些都能通过门 1 和门 3）：
    #   localtime    /usr/share/zoneinfo/localtime 是指回 /etc/localtime 的
    #                链接，装上去就成了符号链接自我循环
    #   posixrules   软链到 America/New_York，用户会莫名其妙拿到纽约时间
    #   Factory      合法 TZif 但不属于任何地区，缩写只会是 -00
    #   right/*      带闰秒，比 UTC 快约 27 秒 —— Debian 上没有，
    #                RHEL/Arch 的 zoneinfo 里有，属于发布后才暴露的坑
    #   posix/*      同一时区的副本，没有理由选它
    case "$tz" in
        localtime|posixrules|Factory) return 1 ;;
        right/*|posix/*)              return 1 ;;
    esac

    # 门 3：必须真实存在且是普通文件（跟随符号链接）。挡掉 'Asia'
    # 这种只写了目录名的输入，也挡掉失效链接。
    f="$TIME_ZONEINFO/$tz"
    [[ -f "$f" ]] || return 1

    # 门 4：内容得真是时区数据
    _time_tz_is_tzfile "$f"
}

# 无效时给一句有指向性的说明，省得用户对着「无效」两个字猜
_time_tz_hint() {
    local tz="$1" head
    local f="$TIME_ZONEINFO/$tz"
    if [[ "$tz" == *..* ]]; then
        log_info "时区名里不允许出现 .."
        return 0
    fi
    head="${tz%%/*}"
    if [[ -d "$TIME_ZONEINFO/$tz" ]]; then
        log_info "$tz 是个目录，请写到具体城市，例如 $(_time_tz_suggest "$tz")"
    elif [[ -f "$f" ]]; then
        log_info "$f 不是时区数据文件，换个名字试试"
    elif [[ -d "$TIME_ZONEINFO/$head" ]]; then
        log_info "提示: ls $TIME_ZONEINFO/$head 可以看到该地区下有哪些城市"
    elif [[ ! -d "$TIME_ZONEINFO" ]]; then
        log_info "$TIME_ZONEINFO 不存在，需要先安装 tzdata"
    fi
    return 0
}

# 目录名 → 该目录下第一个真实时区，只用作提示
_time_tz_suggest() {
    local dir="$TIME_ZONEINFO/$1" f
    if [[ -d "$dir" ]]; then
        for f in "$dir"/*; do
            [[ -f "$f" ]] || continue
            _time_tz_is_tzfile "$f" || continue
            printf '%s/%s' "$1" "$(basename "$f")"
            return 0
        done
    fi
    printf '%s/城市名' "$1"
}

# 偏移与缩写。必须现算 —— Etc/GMT+8 是 POSIX 反向记法（实际 -0800），
# 夏令时也会让写死的值出错。
_time_tz_offset() { TZ="$1" date '+%z' 2>/dev/null; }

_time_tz_label() {
    local tz="$1" abbr off
    abbr="$(TZ="$tz" date '+%Z' 2>/dev/null)"
    off="$(_time_tz_offset "$tz")"
    if [[ -n "$off" ]]; then
        printf '%s (%s, %s)' "$tz" "${abbr:-?}" "$off"
    else
        printf '%s' "$tz"
    fi
}

# 硬件时钟是否按本地时间走（/etc/adjtime 第三行是 LOCAL）。
# 命中时改时区会连带改变 RTC 数值的含义，重启后系统时钟会跳 ——
# 这是本功能里唯一会真正动到时钟的操作，必须单独提示。
_time_rtc_is_local() {
    local f=/etc/adjtime
    if [[ -r "$f" ]]; then
        [[ "$(sed -n '3p' "$f" 2>/dev/null)" == "LOCAL" ]] && return 0
    fi
    if _time_have_systemd; then
        [[ "$(_time_td_get LocalRTC)" == "yes" ]] && return 0
    fi
    return 1
}

# ============================================================
# 写入 / 回滚
# ============================================================

# 原子替换符号链接：先在旁边建好，再一次 rename 到位。
# 不用 ln -sfn —— 那是先删后建，中间那一瞬间 /etc/localtime 不存在，
# 此刻读时间的进程会看到 UTC。
_time_tz_link() {
    local target="$1" link="$2" tmp

    # 目标是目录时 mv 会「移进去」而不是替换。GNU 的 -T 能避免，
    # busybox（Alpine）没有 -T，所以在这里先挡一道。
    [[ -d "$link" ]] && return 1

    tmp="${link}.tmp.$$"
    rm -f "$tmp"
    ln -s "$target" "$tmp" 2>/dev/null || return 1

    if mv -T "$tmp" "$link" 2>/dev/null; then
        return 0
    fi
    # 老 coreutils / busybox 的 mv 没有 -T，退回两步式（窗口极短）
    rm -f "$tmp"
    rm -f "$link" && ln -s "$target" "$link"
}

# /etc/timezone 是 Debian 系的约定文件，dpkg-reconfigure tzdata 会读它
# 并把 /etc/localtime 按它重写 —— 只改链接不改它，下次 apt 升级 tzdata
# 时区可能被悄悄改回去。其它发行版没人读这个文件，就不凭空造一个。
_time_tz_write_tzfile() {
    local tz="$1" tmp
    case "$DISTRO_FAMILY" in
        debian) ;;
        *) [[ -e "$TIME_TZFILE" ]] || return 0 ;;
    esac
    tmp="${TIME_TZFILE}.tmp.$$"
    printf '%s\n' "$tz" >"$tmp" 2>/dev/null || { rm -f "$tmp"; return 1; }
    mv -f "$tmp" "$TIME_TZFILE" 2>/dev/null || { rm -f "$tmp"; return 1; }
    return 0
}

_time_tz_apply() {
    local tz="$1"

    # 有 systemd 就交给 timedatectl 管 /etc/localtime：绕过它手工改
    # 会让它的状态和磁盘对不上。
    if _time_have_systemd; then
        if timedatectl set-timezone "$tz" 2>/dev/null; then
            # 但 timedatectl 不碰 /etc/timezone —— 实测 systemd 257 上
            # 文件已存在也不更新，会留下陈旧内容。而 Debian 的 tzdata
            # postinst 与 dpkg-reconfigure tzdata 恰恰读它，于是下一次
            # apt 升级 tzdata 就可能把用户刚设好的时区改回去。所以补齐。
            _time_tz_write_tzfile "$tz" \
                || log_warn "更新 $TIME_TZFILE 失败；时区本身已生效，但升级 tzdata 时可能被改回去"
            return 0
        fi
        log_warn "timedatectl set-timezone 失败，改用直接写文件的方式"
    fi

    _time_tz_link "$TIME_ZONEINFO/$tz" "$TIME_LOCALTIME" || {
        log_err "写入 $TIME_LOCALTIME 失败"
        return 1
    }
    _time_tz_write_tzfile "$tz" || {
        log_err "写入 $TIME_TZFILE 失败"
        return 1
    }
    return 0
}

# 记录现场。
#
# /etc/localtime 是二进制 tzfile，含 NUL 字节，$(cat) 那种存内存的写法
# （05-swap 的 fstab、04-network 的 resolv.conf 用的）会把它毁掉，还原时
# 就得到一个损坏的文件。所以按字节复制到临时目录 —— 和 _net_snapshot 一样。
# cp -a 还有个好处：符号链接按链接复制，相对目标的相对性天然保持。
_time_tz_snapshot() {
    TIME_SNAP_DIR=''
    TIME_SNAP_KIND=''
    TIME_SNAP_TZ_EXISTED=''

    TIME_SNAP_DIR="$(mktemp -d 2>/dev/null)" || return 1

    TIME_SNAP_KIND="$(_time_localtime_kind)"
    if [[ "$TIME_SNAP_KIND" != "missing" ]]; then
        cp -a "$TIME_LOCALTIME" "$TIME_SNAP_DIR/localtime" 2>/dev/null || return 1
    fi

    if [[ -e "$TIME_TZFILE" ]]; then
        TIME_SNAP_TZ_EXISTED=1
        cp -a "$TIME_TZFILE" "$TIME_SNAP_DIR/timezone" 2>/dev/null || return 1
    fi
    return 0
}

_time_tz_snapshot_cleanup() {
    [[ -n "${TIME_SNAP_DIR:-}" && -d "${TIME_SNAP_DIR:-}" ]] && rm -rf "$TIME_SNAP_DIR"
    TIME_SNAP_DIR=''
    return 0
}

_time_tz_rollback() {
    local old="${TIME_SNAP_OLD_TZ:-}"

    # 原时区名有效且 systemd 在管，就交回 timedatectl 还原 ——
    # 它同时管着 /etc/localtime 和 /etc/timezone，手工改容易留下不一致
    if [[ -n "$old" ]] && _time_have_systemd && _time_tz_valid "$old"; then
        if timedatectl set-timezone "$old" 2>/dev/null; then
            # timedatectl 只改 /etc/localtime，不碰 /etc/timezone，
            # 不补这一下回滚后那里会留着新时区（见 _time_tz_apply 里的说明）
            _time_tz_write_tzfile "$old" 2>/dev/null \
                || log_warn "还原 $TIME_TZFILE 失败，请手动检查"
            _time_tz_snapshot_cleanup
            return 0
        fi
    fi

    [[ -n "${TIME_SNAP_DIR:-}" && -d "${TIME_SNAP_DIR:-}" ]] || return 0

    if [[ -n "${TIME_SNAP_KIND:-}" && "${TIME_SNAP_KIND}" != "missing" ]]; then
        rm -f "$TIME_LOCALTIME"
        cp -a "$TIME_SNAP_DIR/localtime" "$TIME_LOCALTIME" 2>/dev/null || true
    else
        rm -f "$TIME_LOCALTIME"
    fi

    if [[ -n "${TIME_SNAP_TZ_EXISTED:-}" ]]; then
        cp -a "$TIME_SNAP_DIR/timezone" "$TIME_TZFILE" 2>/dev/null || true
    else
        rm -f "$TIME_TZFILE"      # 原本没有就得删掉，不能留个空文件
    fi

    _time_tz_snapshot_cleanup
    return 0
}

# 写入后验证。不通过则输出原因。
#
# 不能用 TZ="$tz" date 判断好坏 —— 名字无效时它会静默退回 +0000 而不报错。
# 所以只断言两件能直接检验的事：链接身份、内容是真正的 tzfile。
#
# 曾经这里还有第三条「unset TZ 的 date 与 TZ=$tz 的 date 结果应当一致」。
# 去掉了：它读的是全局 /etc/localtime 而不是本模块的 TIME_LOCALTIME，
# 换路径就没法测；而且前两条已经蕴含了它（链接正好指向那个文件，两边
# 读的就是同一个 tzfile），它只能带来夏令时临界点上跨秒的误报。
_time_tz_verify() {
    local tz="$1" want raw
    want="$TIME_ZONEINFO/$tz"

    [[ -L "$TIME_LOCALTIME" ]] || { printf '不是符号链接'; return 1; }

    # 比较 readlink -f 的结果而不是原始链接目标：timedatectl 写的是
    # 绝对路径，手工写法可能用 ../usr/share/zoneinfo 这类相对路径。
    # 但 zoneinfo 里 UTC → Etc/UTC、GMT → Etc/GMT 以及大量地区别名
    # （America/Montreal → Toronto）本身就是符号链接，readlink -f 会
    # 一路解析到底，和 want 对不上。所以两边都按同一规则解析后再比。
    raw="$(readlink -f "$TIME_LOCALTIME" 2>/dev/null)"
    [[ "$raw" == "$(readlink -f "$want" 2>/dev/null)" ]] \
        || { printf '链接指向别处'; return 1; }
    _time_tz_is_tzfile "$TIME_LOCALTIME" || { printf '不是 TZif 文件'; return 1; }
    return 0
}

# ============================================================
# 1) 状态查看（只读）
# ============================================================
time_status() {
    local tz kind

    ui_section "当前时间"
    # 本进程若带着 TZ 环境变量，date 显示的是 TZ 的结果而不是系统时区 ——
    # 这正是「改了时区却没生效」最常见的误诊来源，先把它摆出来
    if [[ -n "${TZ:-}" ]]; then
        ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')  ${C_YELLOW}← 受环境变量 TZ=$TZ 影响${C_RESET}"
    else
        ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    fi
    ui_kv "UTC 时间" "$(date -u '+%Y-%m-%d %H:%M:%S')"
    ui_kv "时间戳" "$(date +%s)"

    ui_section "时区"
    if tz="$(_time_tz_current)"; then
        ui_kv "时区" "$(_time_tz_label "$tz")"
    else
        ui_kv "时区" "读不出名字"
    fi
    ui_kv "来源" "$(_time_tz_source_label)"

    kind="$(_time_localtime_kind)"
    case "$kind" in
        symlink)
            ui_kv "$TIME_LOCALTIME" "符号链接 → $(readlink "$TIME_LOCALTIME" 2>/dev/null)"
            [[ -e "$TIME_LOCALTIME" ]] || printf '  %s但链接已失效（date 会静默按 UTC 走）%s\n' \
                "$C_YELLOW" "$C_RESET"
            ;;
        copy)
            ui_kv "$TIME_LOCALTIME" "普通文件（$(stat -c %s "$TIME_LOCALTIME" 2>/dev/null || echo '?') 字节的时区副本）"
            ;;
        *)
            ui_kv "$TIME_LOCALTIME" "不存在（等同 UTC）"
            ;;
    esac

    if [[ -r "$TIME_TZFILE" ]]; then
        ui_kv "$TIME_TZFILE" "$(head -n1 "$TIME_TZFILE" 2>/dev/null)"
    else
        ui_kv "$TIME_TZFILE" "不存在"
    fi

    if [[ -n "${tz:-}" ]] && ! _time_tz_valid "$tz"; then
        printf '  %s时区名 %s 在 %s 下没有对应的时区文件，这个时区可能已失效%s\n' \
            "$C_YELLOW" "$tz" "$TIME_ZONEINFO" "$C_RESET"
    fi

    ui_section "NTP 自动校时（固定 Cloudflare + Google）"

    ui_section "服务"
    if _time_tsync_installed; then
        if _time_tsync_active; then
            ui_kv "systemd-timesyncd" "运行中"
        else
            ui_kv "systemd-timesyncd" "已安装，未运行"
        fi
    else
        ui_kv "systemd-timesyncd" "未安装"
    fi
    if _time_have_systemd; then
        ui_kv "开机自启" "$(systemctl is-enabled systemd-timesyncd 2>/dev/null || echo 未知)"
        ui_kv "NTP 已启用" "$(_time_td_get NTP)"
        ui_kv "已同步" "$(_time_td_get NTPSynchronized)"
    else
        ui_kv "systemd" "未运行"
    fi

    ui_section "上游（本工具配置）"
    local ours
    ours="$(_time_tsync_ours)"
    if [[ -n "${ours// /}" ]]; then
        ui_kv "服务器" "${ours}"
    else
        ui_kv "服务器" "本工具未配置（启用后写死 Cloudflare + Google）"
    fi
    local cur
    cur="$(_time_tsync_current_server)"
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
    done < <(_time_tsync_conflict_units)
    holders="$(_time_tsync_port123_holders)"
    if [[ -n "$holders" ]]; then
        found=1
        printf '  %s!%s 123 端口被占用: %s\n' "$C_YELLOW" "$C_RESET" "$(printf '%s' "$holders" | tr '\n' ' ')"
    fi
    ((found)) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    ui_section "启用时将被清空的配置"
    local found_conf=0 f
    if [[ -e "$TIME_TSYNC_MAIN_CONF" ]]; then
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$TIME_TSYNC_MAIN_CONF"
    fi
    shopt -s nullglob
    for f in "$TIME_TSYNC_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$f"
    done
    shopt -u nullglob
    ((found_conf)) || printf '  %s无%s\n' "$C_DIM" "$C_RESET"

    ui_section "时区数据库"
    if [[ -d "$TIME_ZONEINFO" ]]; then
        ui_kv "目录" "$TIME_ZONEINFO"
        ui_kv "时区文件" "$(find -L "$TIME_ZONEINFO" -type f 2>/dev/null | wc -l | tr -d ' ') 个"
    else
        ui_kv "目录" "$TIME_ZONEINFO（不存在，需要安装 tzdata）"
    fi

    module_end
}

# ============================================================
# 2) 设置时区
# ============================================================

# 常用时区。偏移不写死，选择时用 TZ=<zone> date 现算。
TIME_ZONE_LIST=(
    "Asia/Shanghai" "Asia/Urumqi" "Asia/Hong_Kong" "Asia/Taipei"
    "Asia/Tokyo" "Asia/Seoul" "Asia/Singapore" "Asia/Bangkok"
    "Asia/Kolkata" "Asia/Dubai"
    "Europe/London" "Europe/Paris" "Europe/Moscow"
    "America/New_York" "America/Los_Angeles"
    "UTC"
)
TIME_ZONE_NOTE=(
    "中国标准时间" "中国新疆时间" "香港" "台北"
    "日本" "韩国" "新加坡" "泰国"
    "印度" "阿联酋"
    "英国" "中欧" "俄罗斯（莫斯科）"
    "美国东部" "美国西部"
    "协调世界时"
)

# 确认并切换时区。调用前调用方已画好界面。
_time_tz_change() {
    local tz="$1" cur='' now after

    module_begin "切换时区"

    # ---- 1. 验证：不过就一个文件都不动 ----
    # 返回 0 而不是 1：这是处理得了的输入错误，不是故障。返回非 0 会让
    # run_submenu 再补一句「返回码 1」并二次暂停，反而把话说糊了。
    if ! _time_tz_valid "$tz"; then
        log_err "「$tz」不是有效的时区名，未做任何修改。"
        _time_tz_hint "$tz"
        module_end
        return 0
    fi

    cur="$(_time_tz_current || true)"
    if [[ "$tz" == "$cur" ]]; then
        log_info "当前时区已经是 $tz，无需修改。"
        module_end
        return 0
    fi

    # ---- 2. 预览 ----
    module_begin "确认变更"
    ui_section "时区"
    if [[ -n "$cur" ]]; then
        ui_kv "当前" "$(_time_tz_label "$cur")"
    else
        ui_kv "当前" "读不出名字"
    fi
    ui_kv "改为" "$(_time_tz_label "$tz")"

    ui_section "将写入"
    if _time_have_systemd; then
        ui_kv "方式" "timedatectl set-timezone"
    else
        ui_kv "方式" "直接写文件（未运行 systemd）"
    fi
    ui_kv "$TIME_LOCALTIME" "符号链接 → $TIME_ZONEINFO/$tz"
    ui_kv "$TIME_TZFILE" "$tz"

    ui_section "将备份（仅失败回滚用，成功后删除）"
    case "$(_time_localtime_kind)" in
        symlink) ui_kv "$TIME_LOCALTIME" "记下链接目标 → $(readlink "$TIME_LOCALTIME" 2>/dev/null)" ;;
        copy)    ui_kv "$TIME_LOCALTIME" "整份复制到临时目录（二进制，不能存内存）" ;;
        *)       printf '  %s%s 不存在，无需备份%s\n' "$C_DIM" "$TIME_LOCALTIME" "$C_RESET" ;;
    esac
    if [[ -e "$TIME_TZFILE" ]]; then
        ui_kv "$TIME_TZFILE" "整份复制到临时目录"
    else
        printf '  %s%s 不存在，无需备份（回滚时会删掉它）%s\n' "$C_DIM" "$TIME_TZFILE" "$C_RESET"
    fi

    ui_section "不受影响"
    printf '  %s不会删除或清空任何目录，不卸载任何软件包%s\n' "$C_DIM" "$C_RESET"
    if _time_rtc_is_local; then
        printf '\n'
        log_warn "硬件时钟当前按「本地时间」解释（/etc/adjtime 为 LOCAL，或 LocalRTC=yes）。"
        log_warn "这种配置下改时区会连带改变 RTC 数值的含义，重启后系统时钟可能跳变。"
        log_info "建议先执行: timedatectl set-local-rtc 0（把硬件时钟改回 UTC）"
    else
        printf '  %s硬件时钟与 /etc/adjtime 一律不动%s\n' "$C_DIM" "$C_RESET"
    fi

    printf '\n'
    if ! confirm "确认切换时区?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    # ---- 3. 执行 ----
    module_begin "执行变更"

    if _time_localtime_mountinfo >/dev/null; then
        # 容器里 -v /etc/localtime:/etc/localtime 很常见：改它等于改宿主机
        log_err "$TIME_LOCALTIME 是被挂载进来的，容器内改它等于改宿主机的时区。"
        log_info "请在宿主机上设置时区，或用 -e TZ=Asia/Shanghai 给容器单独指定。"
        module_end
        return 1
    fi

    TIME_SNAP_OLD_TZ="$cur"
    if ! _time_tz_snapshot; then
        log_err "无法备份现有配置，为安全起见不做任何修改。"
        _time_tz_snapshot_cleanup
        module_end
        return 1
    fi

    if ! _time_tz_apply "$tz"; then
        log_err "写入失败，正在回滚..."
        _time_tz_rollback
        log_info "已恢复到变更前的状态。"
        module_end
        return 1
    fi
    log_ok "已写入"

    # ---- 4. 验证 ----
    if ! now="$(_time_tz_verify "$tz")"; then
        log_err "验证未通过（$now），正在回滚..."
        _time_tz_rollback
        after="$(_time_tz_current || true)"
        if [[ "$after" == "$cur" ]]; then
            log_ok "已恢复到变更前的时区 ${cur:-（无）}。"
        else
            log_err "回滚后读到 ${after:-未知}，请手动检查 $TIME_LOCALTIME"
        fi
        module_end
        return 1
    fi

    _time_tz_snapshot_cleanup
    log_ok "时区已切换为 $tz"

    ui_section "当前时间"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    ui_kv "UTC 时间" "$(date -u '+%Y-%m-%d %H:%M:%S')"
    printf '\n  %s若某个程序自带 TZ 环境变量，它仍按自己的时区走，不受这里影响。%s\n' \
        "$C_DIM" "$C_RESET"
    module_end
}

# ------------------------------------------------------------
# 浏览全部时区
#
# zoneinfo 下光文件名就有四百多个（America 一个地区 157 个），
# 平铺成一个菜单既列不下也没法看，所以按地区分组 + 分页。
# ------------------------------------------------------------

# 终端行数，用来定分页大小。取不到就按 24 行算。
_time_term_rows() {
    local r="${LINES:-0}"
    (( r > 0 )) || r="$(tput lines 2>/dev/null || echo 24)"
    [[ "$r" =~ ^[0-9]+$ ]] || r=24
    (( r >= 12 )) || r=12
    printf '%s' "$r"
}

# 地区名 → 中文标签。空串代表顶层那些不属于任何地区的时区。
_time_zone_region_label() {
    case "$1" in
        "")         printf '其它' ;;
        Africa)     printf '非洲' ;;
        America)    printf '美洲' ;;
        Antarctica) printf '南极洲' ;;
        Arctic)     printf '北极' ;;
        Asia)       printf '亚洲' ;;
        Atlantic)   printf '大西洋' ;;
        Australia)  printf '澳大利亚' ;;
        Etc)        printf 'Etc（固定偏移）' ;;
        Europe)     printf '欧洲' ;;
        Indian)     printf '印度洋' ;;
        Pacific)    printf '太平洋' ;;
        US|Canada|Brazil|Chile|Mexico)
                    printf '%s（旧式别名）' "$1" ;;
        *)          printf '%s' "$1" ;;
    esac
}

# 某地区下真正可用的时区，每行一个（已按名字排序）。
# 地区名为空 = 顶层散装时区（UTC / GMT 这些）。
_time_zone_list_region() {
    local base f
    if [[ -z "$1" ]]; then
        base="$TIME_ZONEINFO"
        find -L "$base" -maxdepth 1 -type f 2>/dev/null | sort | while IFS= read -r f; do
            f="${f#"$TIME_ZONEINFO"/}"
            _time_tz_valid "$f" && printf '%s\n' "$f"
        done
        return 0
    fi

    base="$TIME_ZONEINFO/$1"
    [[ -d "$base" ]] || return 0
    # 递归：America 底下还有 Argentina / Indiana / Kentucky / North_Dakota 一层
    find -L "$base" -type f 2>/dev/null | sort | while IFS= read -r f; do
        f="${f#"$TIME_ZONEINFO"/}"
        _time_tz_valid "$f" && printf '%s\n' "$f"
    done
    return 0
}

_time_zone_count_region() {
    _time_zone_list_region "$1" | wc -l | tr -d ' '
}

# 全部地区（含用空串表示的顶层）。空的地区由调用方按数量过滤掉。
_time_zone_regions() {
    local d
    for d in "$TIME_ZONEINFO"/*/; do
        [[ -d "$d" ]] || continue
        printf '%s\n' "$(basename "$d")"
    done
    printf '\n'      # 顶层散装
    return 0
}

# 分页菜单。选中把下标写进 UI_CHOICE，放弃写 -1。
#
# 不用 ui_menu：它一次把所有选项铺完，一百多项会直接冲掉整个回滚缓冲，
# 用户得拿终端回滚当翻页用。这里按终端高度算每页条数，n/p 翻页、q 放弃。
_time_menu_paged() {
    local title="$1" arr_ref="$2"
    local -n _pg="$arr_ref"
    local total=${#_pg[@]}
    local per rows pages page=0 i start end choice err=''

    rows="$(_time_term_rows)"
    per=$(( rows - 16 ))          # 减掉横幅、标题、翻页提示与输入提示占的行
    (( per >= 8 ))  || per=8
    (( per <= 40 )) || per=40

    pages=$(( (total + per - 1) / per ))
    (( pages >= 1 )) || pages=1

    UI_CHOICE=-1
    while true; do
        ui_screen
        ui_title "$title（第 $(( page + 1 ))/$pages 页 · 共 $total 项）"
        # 每次都重画屏幕，报错得画在重画之后，否则会被清掉看不见
        [[ -n "$err" ]] && { printf ' %s%s%s\n\n' "$C_RED" "$err" "$C_RESET"; err=''; }

        start=$(( page * per ))
        end=$(( start + per ))
        (( end <= total )) || end=$total
        for (( i=start; i<end; i++ )); do
            printf ' %s%3d)%s %s\n' "$C_BCYAN" $(( i + 1 )) "$C_RESET" "${_pg[i]}"
        done

        printf '\n '
        (( page > 0 ))        && printf '%sn)%s 上一页  ' "$C_DIM" "$C_RESET"
        (( page < pages - 1 )) && printf '%sp)%s 下一页  ' "$C_DIM" "$C_RESET"
        printf '%sq)%s 放弃\n\n' "$C_DIM" "$C_RESET"

        printf '%s请输入序号%s %s[1-%d]%s: ' "$C_BYELLOW" "$C_RESET" "$C_DIM" "$total" "$C_RESET"
        ui_read choice || { printf '\n'; UI_CHOICE=-1; return 0; }

        case "$choice" in
            q|Q) UI_CHOICE=-1; return 0 ;;
            n|N) (( page < pages - 1 )) && page=$(( page + 1 )); continue ;;
            p|P) (( page > 0 )) && page=$(( page - 1 )); continue ;;
        esac
        if [[ "$choice" =~ ^[0-9]+$ ]] && (( choice >= 1 && choice <= total )); then
            UI_CHOICE=$(( choice - 1 ))
            return 0
        fi
        err="无效输入，请输入序号或用 n / p / q"
    done
}

# 按地区浏览全部时区。选中的时区名写进 TIME_PICKED_TZ，空串表示放弃。
#
# 结果走全局变量而不是 stdout：这个函数要画好几屏界面，那些输出也在
# stdout 上，用 tz="$(_time_zone_browse)" 接结果会把界面文字一起接走，
# 于是「时区名」变成一整屏菜单，验证必然不过。
_time_zone_browse() {
    local regions=() items=() zones=() r n='' tz=''

    TIME_PICKED_TZ=''

    while IFS= read -r r; do
        n="$(_time_zone_count_region "$r")"
        (( n > 0 )) || continue
        regions+=("$r")
        items+=("$(_time_zone_region_label "$r")|$n 个")
    done < <(_time_zone_regions)

    module_begin "全部时区"
    if (( ${#regions[@]} == 0 )); then
        log_warn "$TIME_ZONEINFO 下没有找到可用的时区，可能需要安装 tzdata。"
        module_end
        return 0
    fi

    ui_menu "选择地区" items "← 返回"
    (( UI_CHOICE < 0 )) && return 0
    r="${regions[UI_CHOICE]}"

    while IFS= read -r tz; do
        [[ -n "$tz" ]] && zones+=("$tz")
    done < <(_time_zone_list_region "$r")
    (( ${#zones[@]} > 0 )) || return 0

    _time_menu_paged "时区 · $(_time_zone_region_label "$r")" zones || return 0
    (( UI_CHOICE >= 0 )) || return 0
    TIME_PICKED_TZ="${zones[UI_CHOICE]}"
    return 0
}

time_set_tz() {
    require_root

    local i tz='' items=() zones=() custom_idx=0 browse_idx=0 cur=''

    cur="$(_time_tz_current || true)"

    # 表里编的时区理论上都在，但精简过的 tzdata 可能缺 —— 缺的不进菜单，
    # 所以要用 zones 另存一份，保证下标与菜单项严格对应
    for (( i=0; i<${#TIME_ZONE_LIST[@]}; i++ )); do
        tz="${TIME_ZONE_LIST[i]}"
        _time_tz_valid "$tz" || continue
        zones+=("$tz")
        items+=("$tz|${TIME_ZONE_NOTE[i]}  UTC$(_time_tz_offset "$tz")")
    done
    browse_idx=${#zones[@]}
    items+=("按地区浏览全部时区|按地区分组，分页显示")
    custom_idx=$(( browse_idx + 1 ))
    items+=("手动输入时区名|如 America/New_York、Europe/Berlin")

    module_begin "设置时区"
    if [[ -n "$cur" ]]; then
        ui_kv "当前时区" "$(_time_tz_label "$cur")"
    else
        ui_kv "当前时区" "读不出名字"
    fi
    if [[ ! -d "$TIME_ZONEINFO" ]]; then
        log_warn "$TIME_ZONEINFO 不存在，需要先安装 tzdata 才能设置时区。"
        module_end
        return 1
    fi

    ui_menu "选择时区" items "← 放弃修改"
    (( UI_CHOICE < 0 )) && return 0

    if (( UI_CHOICE == browse_idx )); then
        _time_zone_browse
        tz="$TIME_PICKED_TZ"
        [[ -n "$tz" ]] || return 0
    elif (( UI_CHOICE == custom_idx )); then
        module_begin "手动输入时区名"
        printf '  %s时区名形如 地区/城市，可用 ls %s/地区 查看%s\n\n' \
            "$C_DIM" "$TIME_ZONEINFO" "$C_RESET"
        while true; do
            if ! ask "时区名（直接回车放弃）" ""; then
                log_info "输入中断，已取消。"
                return 0
            fi
            tz="${REPLY//[[:space:]]/}"
            if [[ -z "$tz" ]]; then
                log_info "未输入，已取消。"
                return 0
            fi
            if _time_tz_valid "$tz"; then
                break
            fi
            log_warn "「$tz」不是有效的时区名"
            _time_tz_hint "$tz"
        done
    else
        tz="${zones[UI_CHOICE]}"
    fi

    _time_tz_change "$tz"
}

# ============================================================
# NTP 自动校时（systemd-timesyncd，固定 Cloudflare + Google）
#
# chrony / ntpd 等视为冲突服务直接卸载，不再提供「通用 NTP 后端」分支。
# ============================================================
TIME_TSYNC_MAIN_CONF="${TIME_TSYNC_MAIN_CONF:-/etc/systemd/timesyncd.conf}"
TIME_TSYNC_DROPIN_DIR="${TIME_TSYNC_DROPIN_DIR:-/etc/systemd/timesyncd.conf.d}"
TIME_TSYNC_OUR_DROPIN="${TIME_TSYNC_OUR_DROPIN:-$TIME_TSYNC_DROPIN_DIR/99-vansour-timesyncd.conf}"
TIME_TSYNC_STATE_DIR="${TIME_TSYNC_STATE_DIR:-/run/vansour-timesyncd}"
TIME_TSYNC_WATCHDOG_UNIT="${TIME_TSYNC_WATCHDOG_UNIT:-vansour-timesyncd-rollback}"
TIME_TSYNC_WATCHDOG_DELAY="${TIME_TSYNC_WATCHDOG_DELAY:-120}"
TIME_TSYNC_WAIT_SYNC="${TIME_TSYNC_WAIT_SYNC:-15}"

# 固定上游：只写域名，不写 IP。域名由 timesyncd 自己解析，
# 解析走的是系统当前 DNS，所以不需要在这里区分 IPv4 / IPv6。
TIME_TSYNC_SERVERS=(time.cloudflare.com time.google.com)

# 会与 timesyncd 抢 123 端口的校时服务。单元名 -> 各发行版的包名。
TIME_TSYNC_CONFLICT_UNITS=(chrony chronyd ntpd ntpsec openntpd ntpdate)
TIME_TSYNC_CONFLICT_PKGS_DEB=(chrony ntp ntpsec openntpd ntpdate)
TIME_TSYNC_CONFLICT_PKGS_RHEL=(chrony ntp ntpsec openntpd ntpdate)

# 卸载预览里出现这些就整体中止 —— 与校时无关，丢了会伤系统。
TIME_TSYNC_PURGE_FORBIDDEN=(systemd openssh-server linux-image grub initramfs-tools)

_time_tsync_unit_installed() {
    local u="$1" d
    for d in /etc/systemd/system /run/systemd/system \
             /usr/lib/systemd/system /lib/systemd/system; do
        [[ -f "$d/$u.service" ]] && return 0
    done
    return 1
}

_time_tsync_installed() {
    _time_tsync_unit_installed systemd-timesyncd
}

# 只查服务状态。timedatectl show 实测不会经 D-Bus 拉起服务
# （与 resolvectl 不同），但 show-timesync 会，所以它只在服务已运行时用。
_time_tsync_active() {
    have_cmd systemctl || return 1
    systemctl is-active --quiet systemd-timesyncd 2>/dev/null
}

_time_tsync_ntp_enabled() {
    [[ "$(_time_td_get NTP)" == "yes" ]]
}

# 当前在跟谁同步。服务没在跑就返回空 —— 调用 show-timesync 会触发
# D-Bus 激活，把用户手动停掉的服务拉起来（06 模块里踩过）。
_time_tsync_current_server() {
    local srv=''
    _time_tsync_active || return 0
    have_cmd timeout || return 0
    srv="$(timeout 3 timedatectl show-timesync --property=ServerName --value 2>/dev/null)" || return 0
    printf '%s' "$srv"
}

# 本工具配置的服务器（不含主配置里的 NTP=）。
_time_tsync_ours() {
    [[ -r "$TIME_TSYNC_OUR_DROPIN" ]] || return 0
    grep -E '^[[:space:]]*NTP=' "$TIME_TSYNC_OUR_DROPIN" 2>/dev/null \
        | tail -n1 | cut -d= -f2-
}

# 123 端口上不是 timesyncd 自己的监听者。
_time_tsync_port123_holders() {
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
_time_tsync_conflict_units() {
    local u
    for u in "${TIME_TSYNC_CONFLICT_UNITS[@]}"; do
        _time_tsync_unit_installed "$u" && printf '%s\n' "$u"
    done
}

_time_tsync_pkg_installed() {
    case "$DISTRO_FAMILY" in
        debian) dpkg-query -W -f='${Status}' "$1" 2>/dev/null | grep -q 'install ok installed' ;;
        rhel)   rpm -q "$1" >/dev/null 2>&1 ;;
        *)      return 1 ;;
    esac
}

_time_tsync_conflict_pkgs() {
    local list_name=""
    case "$DISTRO_FAMILY" in
        debian) list_name="TIME_TSYNC_CONFLICT_PKGS_DEB" ;;
        rhel)   list_name="TIME_TSYNC_CONFLICT_PKGS_RHEL" ;;
        *)      return 0 ;;
    esac
    local -n _tp="$list_name"
    local p
    for p in "${_tp[@]}"; do
        _time_tsync_pkg_installed "$p" && printf '%s\n' "$p"
    done
}

# 卸载模拟。输出每行一个包名，与 07/08 的实现保持同一套解析。
_time_tsync_remove_simulate() {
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

_time_tsync_purge_guard() {
    local removal="$1" line bad tok
    while IFS= read -r line; do
        [[ -n "$line" ]] || continue
        for tok in $line; do
            tok="${tok%%:*}"
            for bad in "${TIME_TSYNC_PURGE_FORBIDDEN[@]}"; do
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
_time_tsync_snapshot() {
    local dir="$TIME_TSYNC_STATE_DIR" u state

    rm -rf "$dir"
    mkdir -p "$dir" || return 1

    # 主配置与 drop-in 目录下的全部文件。启用时两者都会被删掉换成本
    # 工具的一份，所以回滚必须把这些原样放回 —— 包括别的工具写的 drop-in。
    # 主配置与我们自己的目标文件必须无条件列入（即使还不存在）——
    # 回滚要负责把它们删掉，只记「当时存在的文件」会漏掉我们新建的那份。
    local -a victims=("$TIME_TSYNC_MAIN_CONF" "$TIME_TSYNC_OUR_DROPIN")
    local f
    shopt -s nullglob
    for f in "$TIME_TSYNC_DROPIN_DIR"/*; do
        [[ -f "$f" ]] || continue
        [[ "$f" == "$TIME_TSYNC_OUR_DROPIN" ]] && continue
        victims+=("$f")
    done
    shopt -u nullglob
    files_snapshot "$dir/conf" "${victims[@]}" || return 1

    # 服务与 NTP 开关的原始状态
    state="$(systemctl is-enabled systemd-timesyncd 2>/dev/null || true)"
    printf '%s\n' "${state:-disabled}" >"$dir/was_enabled"
    if _time_tsync_active; then printf '1\n' >"$dir/was_active"; else printf '0\n' >"$dir/was_active"; fi
    printf '%s\n' "$(_time_td_get NTP || echo unknown)" >"$dir/ntp_was_enabled"

    # 冲突单元状态
    : >"$dir/units"
    for u in "${TIME_TSYNC_CONFLICT_UNITS[@]}"; do
        state="$(systemctl is-enabled "$u.service" 2>/dev/null || true)"
        printf '%s %s\n' "$u" "${state:-not-found}" >>"$dir/units"
    done

    _time_tsync_snapshot_pkgs >"$dir/packages"
    return 0
}

# 要记的包 = 冲突包 + 模拟卸载会连带删掉的包，输出 pkg=version。
_time_tsync_snapshot_pkgs() {
    local pkgs=() names=() p
    while IFS= read -r p; do
        [[ -n "$p" ]] && pkgs+=("$p")
    done < <(_time_tsync_conflict_pkgs)
    ((${#pkgs[@]})) || return 0

    while IFS= read -r p; do
        [[ -n "$p" ]] && names+=("$p")
    done < <(
        printf '%s\n' "${pkgs[@]}"
        _time_tsync_remove_simulate "${pkgs[@]}" \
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
_time_tsync_rollback() {
    local dir="$TIME_TSYNC_STATE_DIR"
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
_time_tsync_watchdog_arm() {
    local script="$TIME_TSYNC_STATE_DIR/rollback.sh"
    mkdir -p "$TIME_TSYNC_STATE_DIR" || return 1

    {
        printf '#!/usr/bin/env bash\nset -uo pipefail\n'
        declare -f have_cmd log_info log_warn log_ok log_err log_debug \
                    _time_tsync_active _time_tsync_rollback _time_td_get \
                    files_restore _ts _log_write _log_rotate
        # 脚本带 set -u：每个被引用的变量都必须有确定的值，少一个就当场退出。
        printf 'TIME_TSYNC_STATE_DIR=%q\n' "$TIME_TSYNC_STATE_DIR"
        printf 'TIME_TSYNC_MAIN_CONF=%q\n' "$TIME_TSYNC_MAIN_CONF"
        printf 'TIME_TSYNC_DROPIN_DIR=%q\n' "$TIME_TSYNC_DROPIN_DIR"
        printf 'TIME_TSYNC_OUR_DROPIN=%q\n' "$TIME_TSYNC_OUR_DROPIN"
        printf 'DISTRO_FAMILY=%q\n' "${DISTRO_FAMILY:-unknown}"
        printf 'C_RESET=%q C_GREEN=%q C_YELLOW=%q C_BRED=%q C_CYAN=%q C_DIM=%q\n' \
            "${C_RESET:-}" "${C_GREEN:-}" "${C_YELLOW:-}" "${C_BRED:-}" "${C_CYAN:-}" "${C_DIM:-}"
        printf 'LOG_LEVEL=%q LOG_MAX_BYTES=%q LOG_FILE=%q\n' \
            "${LOG_LEVEL:-info}" "${LOG_MAX_BYTES:-1048576}" "${LOG_FILE:-/var/log/linux-toolkit.log}"
        printf '\n'
        printf 'if [[ -e %q ]]; then\n' "$TIME_TSYNC_STATE_DIR/confirmed"
        printf '  echo "已确认校时正常，跳过回滚"\n'
        printf 'else\n'
        printf '  echo "未在时限内确认，开始自动回滚"\n'
        printf '  _time_tsync_rollback\n'
        printf 'fi\n'
        printf 'rm -rf %q\n' "$TIME_TSYNC_STATE_DIR"
    } >"$script" || return 1
    chmod +x "$script" || return 1

    have_cmd systemctl || return 1
    systemctl reset-failed "$TIME_TSYNC_WATCHDOG_UNIT.timer" "$TIME_TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    systemd-run --unit="$TIME_TSYNC_WATCHDOG_UNIT" --on-active="$TIME_TSYNC_WATCHDOG_DELAY" \
        --description="timesyncd 迁移看门狗（超时自动回滚）" \
        /bin/bash "$script" >/dev/null 2>&1 || {
        log_err "无法启动看门狗（systemd-run 失败）。"
        return 1
    }
    log_ok "看门狗已启动：${TIME_TSYNC_WATCHDOG_DELAY} 秒内未确认则自动回滚。"
    return 0
}

_time_tsync_watchdog_confirm() {
    mkdir -p "$TIME_TSYNC_STATE_DIR" && : >"$TIME_TSYNC_STATE_DIR/confirmed" || return 1
    systemctl stop "$TIME_TSYNC_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$TIME_TSYNC_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$TIME_TSYNC_WATCHDOG_UNIT.timer" "$TIME_TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    return 0
}

_time_tsync_watchdog_cleanup() {
    systemctl stop "$TIME_TSYNC_WATCHDOG_UNIT.timer" >/dev/null 2>&1 || true
    systemctl stop "$TIME_TSYNC_WATCHDOG_UNIT.service" >/dev/null 2>&1 || true
    systemctl reset-failed "$TIME_TSYNC_WATCHDOG_UNIT.timer" "$TIME_TSYNC_WATCHDOG_UNIT.service" \
        >/dev/null 2>&1 || true
    rm -rf "$TIME_TSYNC_STATE_DIR"
    return 0
}

# ============================================================
# 写入 / 验证
# ============================================================
# 写 drop-in。空 NTP= 是必需的：NTP= 在 systemd 里是追加语义，
# 不先清空的话主配置里原有的地址会并进来、被优先尝试。
# FallbackNTP 留空，避免服务器都不通时退回编译进二进制的 pool.ntp.org，
# 与「固定 Cloudflare + Google」相悖。
_time_tsync_write_dropin() {
    local tmp servers="$*"
    mkdir -p "$TIME_TSYNC_DROPIN_DIR" || return 1
    tmp="$(mktemp)" || return 1
    {
        printf '# 由 Linux 一键配置脚本生成，请勿手工编辑\n'
        printf '# 生成方式: 「systemd-timesyncd → 启用 systemd-timesyncd」\n'
        printf '[Time]\n'
        printf 'NTP=\n'
        printf 'NTP=%s\n' "$servers"
        printf 'FallbackNTP=\n'
    } >"$tmp" || { rm -f "$tmp"; return 1; }
    install -m 0644 "$tmp" "$TIME_TSYNC_OUR_DROPIN" || { rm -f "$tmp"; return 1; }
    rm -f "$tmp"
    return 0
}

# 写完后验证。
#   服务在跑、NTP 开关为开、drop-in 里确实是我们要的服务器。
# 首次同步是否完成只作提示：它依赖出站 UDP 123，慢或不通都不代表
# 配置失败，更不该因此回滚 —— 回滚反而会把用户的原管理器卸了又装。
_time_tsync_verify() {
    _time_tsync_active || { printf 'systemd-timesyncd 没有在运行'; return 1; }
    _time_tsync_ntp_enabled || { printf 'NTP 自动校时开关未打开'; return 1; }

    local s
    for s in "${TIME_TSYNC_SERVERS[@]}"; do
        grep -qF -- "$s" "$TIME_TSYNC_OUR_DROPIN" 2>/dev/null \
            || { printf '%s 里没有 %s' "$TIME_TSYNC_OUR_DROPIN" "$s"; return 1; }
    done
    return 0
}

# 等首次同步，只用于展示结果。
_time_tsync_wait_sync() {
    local i
    ((TIME_TSYNC_WAIT_SYNC > 0)) || return 1
    for ((i = 0; i < TIME_TSYNC_WAIT_SYNC; i++)); do
        [[ "$(_time_td_get NTPSynchronized)" == "yes" ]] && { printf '\n'; return 0; }
        printf '.'
        sleep 1
    done
    printf '\n'
    return 1
}

# 应用后的实际状态。不让用户自己去敲 timedatectl —— 结果直接打出来。
_time_show_sync_result() {
    ui_section "校时状态"
    ui_kv "NTP 已启用" "$(_time_td_get NTP)"
    ui_kv "已同步" "$(_time_td_get NTPSynchronized)"
    local srv
    srv="$(_time_tsync_current_server)"
    ui_kv "正在使用" "${srv:-未连接}"

    ui_section "本工具写入的配置"
    if [[ -r "$TIME_TSYNC_OUR_DROPIN" ]]; then
        local line
        while IFS= read -r line; do
            [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
            printf '  %s\n' "$line"
        done <"$TIME_TSYNC_OUR_DROPIN"
    else
        printf '  %s文件不存在%s\n' "$C_DIM" "$C_RESET"
    fi

    ui_section "当前时间"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    ui_kv "UTC 时间" "$(date -u '+%Y-%m-%d %H:%M:%S')"
}

# ============================================================
# 界面
# ============================================================

# ------------------------------------------------------------
# 启用
# ------------------------------------------------------------
time_ntp_on() {
    require_root

    if ! _time_have_systemd; then
        module_begin "启用 systemd-timesyncd"
        log_err "当前系统没有运行 systemd，无法使用 systemd-timesyncd。"
        log_info "非 systemd 系统请用 chrony / openntpd 这类独立校时服务。"
        module_end
        return 1
    fi

    module_begin "启用 systemd-timesyncd"

    # 已经是目标状态就不折腾 —— 尤其不要因为「再跑一次」重启校时服务
    if _time_tsync_active && _time_tsync_ntp_enabled && [[ -e "$TIME_TSYNC_OUR_DROPIN" ]] \
       && [[ ! -e "$TIME_TSYNC_MAIN_CONF" ]] \
       && [[ "$(_time_tsync_ours)" == "${TIME_TSYNC_SERVERS[*]}" ]]; then
        log_info "systemd-timesyncd 已在运行，NTP 已启用，服务器已固定为 ${TIME_TSYNC_SERVERS[*]}。"
        log_info "无需重复启用。"
        module_end
        return 0
    fi

    # ---- 冲突 ----
    local units=() pkgs=() u
    while IFS= read -r u; do [[ -n "$u" ]] && units+=("$u"); done < <(_time_tsync_conflict_units)
    local p
    while IFS= read -r p; do [[ -n "$p" ]] && pkgs+=("$p"); done < <(_time_tsync_conflict_pkgs)

    local removal=''
    if ((${#pkgs[@]})); then
        removal="$(_time_tsync_remove_simulate "${pkgs[@]}")"
        local bad
        if ! bad="$(_time_tsync_purge_guard "$removal")"; then
            log_err "卸载预览里包含关键包「$bad」，已中止，未做任何修改。"
            printf '%s\n' "$removal" | sed 's/^/    /'
            module_end
            return 1
        fi
    fi

    local holders
    holders="$(_time_tsync_port123_holders)"
    if [[ -n "$holders" ]]; then
        log_warn "123 端口被这些程序占用: $(printf '%s' "$holders" | tr '\n' ' ')"
    fi

    # ---- 预览 ----
    module_begin "启用 systemd-timesyncd · 确认"
    ui_section "当前状态"
    ui_kv "服务" "$(_time_tsync_active && echo 运行中 || echo 未运行)"
    ui_kv "NTP 已启用" "$(_time_td_get NTP)"
    ui_kv "已同步" "$(_time_td_get NTPSynchronized)"

    ui_section "将写入的上游（固定）"
    local s
    for s in "${TIME_TSYNC_SERVERS[@]}"; do
        printf '  %s%s%s\n' "$C_BCYAN" "$s" "$C_RESET"
    done
    ui_kv "文件" "$TIME_TSYNC_OUR_DROPIN"

    ui_section "将删除的配置（全新部署）"
    local found_conf=0 f
    if [[ -e "$TIME_TSYNC_MAIN_CONF" ]]; then
        found_conf=1
        printf '  %s-%s %s\n' "$C_RED" "$C_RESET" "$TIME_TSYNC_MAIN_CONF"
    fi
    shopt -s nullglob
    for f in "$TIME_TSYNC_DROPIN_DIR"/*; do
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
    printf '  1. 写入固定服务器到 %s\n' "$TIME_TSYNC_OUR_DROPIN"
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
    if ! _time_tsync_snapshot; then
        log_err "无法保存现场快照，为安全起见不做任何修改。"
        module_end
        return 1
    fi
    log_ok "现场已保存到 $TIME_TSYNC_STATE_DIR"

    if ! _time_tsync_watchdog_arm; then
        log_err "无法启动自动回滚看门狗，为避免失联不做任何修改。"
        _time_tsync_watchdog_cleanup
        module_end
        return 1
    fi

    # ---- 1. 安装（如果需要）----
    if ! _time_tsync_installed; then
        ui_section "安装 systemd-timesyncd"
        pkg_refresh >/dev/null 2>&1 || true
        case "$DISTRO_FAMILY" in
            debian) pkg_install systemd-timesyncd || true ;;
            rhel)   pkg_install systemd-timesyncd || true ;;
            *)      log_warn "当前发行版不支持自动安装，请手动安装 systemd-timesyncd。" ;;
        esac
        if ! _time_tsync_installed; then
            log_err "未找到 systemd-timesyncd 服务单元，无法继续，正在回滚..."
            _time_tsync_watchdog_cleanup
            _time_tsync_rollback
            module_end
            return 1
        fi
        log_ok "已安装 systemd-timesyncd"
    fi

    # ---- 2. 清空原有配置，再写我们那一份 ----
    # 全新部署语义：主配置与 drop-in 目录下的所有文件都删掉，只留
    # $TIME_TSYNC_OUR_DROPIN。留着主配置是没有意义的 —— NTP= 是追加语义，
    # 主配置里的地址会并进来被优先尝试，等于「写死了又没写死」。
    ui_section "清空并写入配置"
    rm -f "$TIME_TSYNC_MAIN_CONF" 2>/dev/null || true
    files_clear_dir "$TIME_TSYNC_DROPIN_DIR"
    log_ok "已清空 $TIME_TSYNC_MAIN_CONF 与 $TIME_TSYNC_DROPIN_DIR"

    if ! _time_tsync_write_dropin "${TIME_TSYNC_SERVERS[@]}"; then
        log_err "写入 $TIME_TSYNC_OUR_DROPIN 失败，正在回滚..."
        _time_tsync_watchdog_cleanup
        _time_tsync_rollback
        module_end
        return 1
    fi
    log_ok "已写入服务器: ${TIME_TSYNC_SERVERS[*]}"

    # ---- 3. 启动服务 + 打开 NTP ----
    ui_section "启动服务"
    systemctl enable systemd-timesyncd >/dev/null 2>&1 || true
    # 用 enable + restart，不用 enable --now：包安装过程可能已把服务拉起，
    # --now 对已在跑的服务不会重启，刚写的 drop-in 就加载不进去。
    if ! systemctl restart systemd-timesyncd 2>/dev/null; then
        log_err "启动 systemd-timesyncd 失败，正在回滚..."
        _time_tsync_watchdog_cleanup
        _time_tsync_rollback
        module_end
        return 1
    fi

    # timedated 会把「系统里有哪些校时服务」缓存起来，刚装好的包它不知道，
    # 于是 set-ntp 直接返回 "NTP not supported"。重启 timedated 让它重扫。
    if [[ "$(_time_td_get NTP)" != "yes" ]]; then
        systemctl restart systemd-timedated >/dev/null 2>&1 || true
    fi
    if ! timedatectl set-ntp true 2>/dev/null; then
        log_warn "timedatectl set-ntp 失败，改用直接启用服务..."
        if ! systemctl enable --now systemd-timesyncd >/dev/null 2>&1; then
            log_err "启用校时失败，正在回滚..."
            _time_tsync_watchdog_cleanup
            _time_tsync_rollback
            module_end
            return 1
        fi
    fi

    # ---- 4. 验证 ----
    ui_section "验证"
    local i
    for ((i = 0; i < 20; i++)); do
        _time_tsync_ntp_enabled && break
        sleep 0.5
    done

    local why=''
    if ! why="$(_time_tsync_verify)"; then
        log_err "验证未通过（$why），正在回滚..."
        _time_tsync_watchdog_cleanup
        _time_tsync_rollback
        module_end
        return 1
    fi
    log_ok "配置已生效，服务器固定为 ${TIME_TSYNC_SERVERS[*]}。"

    printf '\n  %s等待首次同步（最多 %s 秒）' "$C_DIM" "$TIME_TSYNC_WAIT_SYNC"
    if _time_tsync_wait_sync; then
        log_ok "系统时钟已同步。"
    else
        log_warn "等待 ${TIME_TSYNC_WAIT_SYNC} 秒仍未同步，这不代表配置失败。"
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
                        || { log_err "卸载失败，正在回滚..."; _time_tsync_watchdog_cleanup; _time_tsync_rollback; module_end; return 1; }
                    ;;
                rhel)
                    dnf remove -y -- "${pkgs[@]}" >/dev/null 2>&1 \
                        || { log_err "卸载失败，正在回滚..."; _time_tsync_watchdog_cleanup; _time_tsync_rollback; module_end; return 1; }
                    ;;
                *)
                    log_warn "当前发行版不支持自动卸载，请手动移除: ${pkgs[*]}"
                    ;;
            esac
            log_ok "已卸载: ${pkgs[*]}"
        fi

        # 卸载可能把刚验证过的服务弄坏，必须再验一次
        local post=''
        if ! post="$(_time_tsync_verify)"; then
            log_err "卸载冲突服务后验证失败（$post），正在回滚..."
            _time_tsync_watchdog_cleanup
            _time_tsync_rollback
            module_end
            return 1
        fi
        log_ok "卸载后复验通过。"
    fi

    # ---- 6. 确认 ----
    _time_show_sync_result
    ui_section "确认校时"
    printf '\n'
    log_warn "以上为应用后的实际状态，核对无误后确认。"
    log_warn "若 ${TIME_TSYNC_WATCHDOG_DELAY} 秒内没有回来确认，将自动回滚。"
    printf '\n'
    if confirm "校时是否正常？" y; then
        _time_tsync_watchdog_confirm
        _time_tsync_watchdog_cleanup
        log_ok "已确认，看门狗已撤销。"
    else
        log_info "正在立即回滚（不等看门狗）..."
        _time_tsync_watchdog_cleanup
        _time_tsync_rollback
        module_end
        return 1
    fi

    ui_section "完成"
    ui_kv "服务器" "${TIME_TSYNC_SERVERS[*]}"
    ui_kv "配置" "$TIME_TSYNC_OUR_DROPIN"
    ui_kv "NTP 已启用" "$(_time_td_get NTP)"
    ui_kv "已同步" "$(_time_td_get NTPSynchronized)"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    module_end
}


# ============================================================
# 关闭自动校时
# ============================================================
time_ntp_off() {
    require_root

    module_begin "关闭自动校时"

    if ! _time_have_systemd; then
        log_err "当前系统没有运行 systemd，无法使用 systemd-timesyncd。"
        module_end
        return 1
    fi

    local ntp='' i
    ntp="$(_time_td_get NTP)"

    ui_section "当前状态"
    ui_kv "NTP 已启用" "$ntp"
    ui_kv "校时服务" "$(_time_tsync_installed && echo systemd-timesyncd || echo 未安装)"

    if [[ "$ntp" != "yes" ]]; then
        log_info "NTP 自动校时本来就是关闭的，无需操作。"
        module_end
        return 0
    fi

    ui_section "将执行"
    printf '  %s-%s 停用并禁止开机自启 systemd-timesyncd\n' "$C_RED" "$C_RESET"
    printf '  %s-%s 关闭 NTP 自动校时开关\n' "$C_RED" "$C_RESET"

    ui_section "不会做的事"
    printf '  %s不卸载软件包%s\n' "$C_DIM" "$C_RESET"
    printf '  %s不改系统时区、不动 %s%s\n' "$C_DIM" "$TIME_LOCALTIME" "$C_RESET"
    printf '  %s不修改系统时间（当前时间保持，只是不再自动校正）%s\n' "$C_DIM" "$C_RESET"
    printf '  %s不删除 %s（下次启用时继续沿用）%s\n' \
        "$C_DIM" "$TIME_TSYNC_OUR_DROPIN" "$C_RESET"

    printf '\n'
    if ! confirm "确认关闭自动校时?" n; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    module_begin "执行"
    timedatectl set-ntp false 2>/dev/null \
        || log_warn "timedatectl set-ntp false 失败，改用直接停用服务"

    for ((i = 0; i < 10; i++)); do
        ntp="$(_time_td_get NTP)"
        [[ "$ntp" == "no" ]] && break
        sleep 0.5
    done

    if [[ "$ntp" == "no" ]]; then
        systemctl disable --now systemd-timesyncd >/dev/null 2>&1 || true
        log_ok "NTP 自动校时已关闭，系统时间保持当前值不再自动校正。"
    else
        log_warn "NTP 状态仍是 ${ntp:-未知}，可能没关干净。"
        log_info "排查: systemctl status systemd-timesyncd.service"
    fi

    module_end
}

# ============================================================
# 立即校时
#
# systemd-timesyncd 没有一次性同步模式，只能重启它并等一段时间。
# 这里如实说明，不假装能「立刻」完成。
# ============================================================
time_ntp_sync() {
    require_root

    module_begin "立即校时"

    local ok=0 before after

    if ! _time_have_systemd || ! _time_tsync_installed; then
        ui_section "无可用的校时客户端"
        log_warn "systemd-timesyncd 未安装。"
        log_info "请先执行「开启自动校时」装上它，再回来用本功能。"
        module_end
        return 1
    fi

    ui_section "同步前"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    ui_kv "UTC 时间" "$(date -u '+%Y-%m-%d %H:%M:%S')"
    ui_kv "已同步" "$(_time_td_get NTPSynchronized)"

    ui_section "将执行"
    printf '  %s*%s 重启 systemd-timesyncd 触发同步\n' "$C_GREEN" "$C_RESET"
    printf '  %s*%s 等待同步完成（最多 %s 秒）\n' "$C_GREEN" "$C_RESET" "$TIME_SYNC_WAIT"

    ui_section "不受影响"
    printf '  %s时区、NTP 开关状态、配置文件、软件包一律不动%s\n' "$C_DIM" "$C_RESET"
    printf '\n  %ssystemd-timesyncd 没有一次性同步模式，它按自己的节奏走，%s\n' \
        "$C_DIM" "$C_RESET"
    printf '  %s这里只是重启它并等一段时间，不保证立刻完成。%s\n' "$C_DIM" "$C_RESET"

    printf '\n'
    if ! confirm "确认立即校时?" y; then
        log_info "已取消，未做任何修改。"
        module_end
        return 0
    fi

    module_begin "执行校时"
    before="$(date +%s)"

    if systemctl restart systemd-timesyncd >/dev/null 2>&1; then
        printf '  %s等待同步（最多 %s 秒）' "$C_DIM" "$TIME_SYNC_WAIT"
        if _time_tsync_wait_sync; then ok=1; fi
    else
        log_err "重启 systemd-timesyncd 失败。"
    fi

    after="$(date +%s)"

    ui_section "同步后"
    ui_kv "本地时间" "$(date '+%Y-%m-%d %H:%M:%S %Z')"
    ui_kv "UTC 时间" "$(date -u '+%Y-%m-%d %H:%M:%S')"
    ui_kv "本次耗时" "$((after - before)) 秒"
    ui_kv "已同步" "$(_time_td_get NTPSynchronized)"

    printf '\n'
    if ((ok)); then
        log_ok "校时完成。"
    else
        log_warn "未确认同步成功，详见上面的说明。"
    fi

    module_end
    ((ok)) && return 0
    return 1
}

# ============================================================
# 模块入口
# ============================================================
menu_time() {
    local items=(
        "状态查看"
        "设置时区"
        "启用自动校时"
        "关闭自动校时"
        "立即校时"
    )
    local fns=(time_status time_set_tz time_ntp_on time_ntp_off time_ntp_sync)
    run_submenu "时间时区" items fns
}

register_module "time" "时间时区" "menu_time" "时区设置 / NTP 自动校时"
