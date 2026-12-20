//! 时区设置与浏览。
//!
//! 时区名必须先验证通过才允许写入：TZ 指向坏文件时 date 不会报错，
//! 而是静默按 UTC 走 —— 等于悄悄把系统时间搞错，比报错难查得多。

use crate::error::Result;
use crate::log;
use crate::sys::distro::{Distro, Family};
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::ui;
use std::io::Write;
use std::path::{Path, PathBuf};

fn env_path(key: &str, default: &str) -> PathBuf {
    PathBuf::from(std::env::var(key).unwrap_or_else(|_| default.to_string()))
}

pub fn localtime() -> PathBuf {
    env_path("TIME_LOCALTIME", "/etc/localtime")
}
pub fn tzfile() -> PathBuf {
    env_path("TIME_TZFILE", "/etc/timezone")
}
pub fn zoneinfo() -> PathBuf {
    env_path("TIME_ZONEINFO", "/usr/share/zoneinfo")
}

/// 常驻时区列表（ids）与中文注释一一对应。
pub const ZONE_LIST: &[(&str, &str)] = &[
    ("Asia/Shanghai", "中国标准时间"),
    ("Asia/Urumqi", "中国新疆时间"),
    ("Asia/Hong_Kong", "香港"),
    ("Asia/Taipei", "台北"),
    ("Asia/Tokyo", "日本"),
    ("Asia/Seoul", "韩国"),
    ("Asia/Singapore", "新加坡"),
    ("Asia/Bangkok", "泰国"),
    ("Asia/Kolkata", "印度"),
    ("Asia/Dubai", "阿联酋"),
    ("Europe/London", "英国"),
    ("Europe/Paris", "中欧"),
    ("Europe/Moscow", "俄罗斯（莫斯科）"),
    ("America/New_York", "美国东部"),
    ("America/Los_Angeles", "美国西部"),
    ("UTC", "协调世界时"),
];

fn have_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir() && crate::sys::have_cmd("timedatectl")
}

fn td_get(prop: &str) -> Option<String> {
    if !have_systemd() {
        return None;
    }
    let r = RealExec.capture(&cmd(["timedatectl", "show", "-p", prop, "--value"]));
    if r.success() {
        return Some(r.stdout.trim().to_string());
    }
    let r = RealExec.capture(&cmd(["timedatectl", "show", "-p", prop]));
    r.stdout.split_once('=').map(|(_, v)| v.trim().to_string())
}

fn localtime_kind() -> &'static str {
    let p = localtime();
    if let Ok(meta) = std::fs::symlink_metadata(&p) {
        if meta.file_type().is_symlink() {
            "symlink"
        } else if meta.is_file() {
            "copy"
        } else {
            "missing"
        }
    } else {
        "missing"
    }
}

/// 时区名来源。
pub fn tz_current() -> Option<String> {
    if let Some(tz) = td_get("Timezone") {
        if !tz.is_empty() {
            return Some(tz);
        }
    }
    if let Ok(target) = std::fs::read_link(localtime()) {
        let t = target.display().to_string();
        let zi = zoneinfo().display().to_string();
        if let Some(rest) = t.strip_prefix(&format!("{zi}/")) {
            return Some(rest.to_string());
        }
        if let Some(rest) = t.strip_prefix("../usr/share/zoneinfo/") {
            return Some(rest.to_string());
        }
    }
    if let Ok(text) = std::fs::read_to_string(tzfile()) {
        let t: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

pub fn tz_source_label() -> String {
    if have_systemd() && td_get("Timezone").is_some_and(|t| !t.is_empty()) {
        return "timedatectl（systemd 管理）".to_string();
    }
    match localtime_kind() {
        "symlink" => format!("{} 符号链接", localtime().display()),
        "copy" => format!("{} 普通文件（时区副本，读不出名字）", localtime().display()),
        _ => "未知".to_string(),
    }
}

/// 头四字节是不是 TZif（tzfile 魔数）。用 read 而非 head，避免每个文件 fork。
pub fn is_tzfile(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4];
    matches!(f.read_exact(&mut buf), Ok(())) && &buf == b"TZif"
}

/// 四道门：字符集、陷阱名、存在性、内容。
pub fn tz_valid(tz: &str) -> bool {
    if tz.is_empty() {
        return false;
    }
    // 门 1：字符集与分段。禁掉 '.' 既堵死路径穿越，
    // 又排除了 zone.tab / tzdata.zi 这类元数据。
    if !tz.split('/').all(|seg| {
        !seg.is_empty()
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
    }) {
        return false;
    }
    // 门 2：陷阱名
    if matches!(tz, "localtime" | "posixrules" | "Factory") {
        return false;
    }
    if tz.starts_with("right/") || tz.starts_with("posix/") {
        return false;
    }
    // 门 3：存在且是普通文件
    let f = zoneinfo().join(tz);
    if !f.is_file() {
        return false;
    }
    // 门 4：内容
    is_tzfile(&f)
}

pub fn tz_hint(tz: &str) {
    if tz.contains("..") {
        log::info("时区名里不允许出现 ..");
        return;
    }
    let full = zoneinfo().join(tz);
    if full.is_dir() {
        log::info(&format!(
            "{tz} 是个目录，请写到具体城市，例如 {}",
            suggest(tz)
        ));
    } else if full.is_file() {
        log::info(&format!(
            "{} 不是时区数据文件，换个名字试试",
            full.display()
        ));
    } else if let Some(head) = tz.split('/').next() {
        if zoneinfo().join(head).is_dir() {
            log::info(&format!(
                "提示: ls {}/{head} 可以看到该地区下有哪些城市",
                zoneinfo().display()
            ));
        }
    }
    if !zoneinfo().is_dir() {
        log::info(&format!(
            "{} 不存在，需要先安装 tzdata",
            zoneinfo().display()
        ));
    }
}

fn suggest(region: &str) -> String {
    let dir = zoneinfo().join(region);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut names: Vec<String> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_tzfile(p))
            .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .collect();
        names.sort();
        if let Some(n) = names.first() {
            return format!("{region}/{n}");
        }
    }
    format!("{region}/城市名")
}

pub fn tz_offset(tz: &str) -> String {
    // 用 TZ=<zone> date 现算，Etc/GMT+8 是 POSIX 反向记法，写死会错
    let out = std::process::Command::new("date")
        .env("TZ", tz)
        .arg("+%z")
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    }
}

pub fn tz_label(tz: &str) -> String {
    let abbr = std::process::Command::new("date")
        .env("TZ", tz)
        .arg("+%Z")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let off = tz_offset(tz);
    if off.is_empty() {
        tz.to_string()
    } else {
        format!(
            "{tz} ({}, {off})",
            if abbr.is_empty() { "?" } else { &abbr }
        )
    }
}

fn rtc_is_local() -> bool {
    if let Ok(text) = std::fs::read_to_string("/etc/adjtime") {
        if text.lines().nth(2).map(|l| l.trim()) == Some("LOCAL") {
            return true;
        }
    }
    have_systemd() && td_get("LocalRTC").is_some_and(|v| v == "yes")
}

/// /etc/localtime 是不是被挂载进来的（容器常见）。命中返回挂载行。
pub fn localtime_mounted() -> bool {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let target = localtime().display().to_string();
    text.lines()
        .any(|l| l.split_whitespace().nth(4) == Some(target.as_str()))
}

fn write_timezone_file(tz: &str, d: &Distro) -> Result<()> {
    match d.family {
        Family::Debian => {}
        _ => {
            if !tzfile().exists() {
                return Ok(());
            }
        }
    }
    let tmp = tzfile().with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{tz}\n"))?;
    std::fs::rename(&tmp, tzfile())?;
    Ok(())
}

pub fn apply_tz(tz: &str, d: &Distro) -> Result<()> {
    if have_systemd() {
        let r = RealExec.run(&cmd(["timedatectl", "set-timezone", tz]));
        if r.success() {
            // timedatectl 不碰 /etc/timezone；Debian 的 tzdata postinst 读它，
            // 不补齐的话下次升级可能把时区改回去。
            if let Err(e) = write_timezone_file(tz, d) {
                log::warn(&format!(
                    "更新 {} 失败（{e}）；时区本身已生效，但升级 tzdata 时可能被改回去",
                    tzfile().display()
                ));
            }
            return Ok(());
        }
        log::warn("timedatectl set-timezone 失败，改用直接写文件的方式");
    }
    crate::sys::fs::replace_symlink(&zoneinfo().join(tz), &localtime())?;
    write_timezone_file(tz, d)?;
    Ok(())
}

pub fn verify_tz(tz: &str) -> std::result::Result<(), String> {
    let p = localtime();
    if std::fs::symlink_metadata(&p)
        .map(|m| !m.file_type().is_symlink())
        .unwrap_or(true)
    {
        return Err("不是符号链接".to_string());
    }
    let raw = std::fs::canonicalize(&p).map_err(|_| "链接指向别处".to_string())?;
    let want =
        std::fs::canonicalize(zoneinfo().join(tz)).map_err(|_| "目标时区文件不存在".to_string())?;
    if raw != want {
        return Err("链接指向别处".to_string());
    }
    if !is_tzfile(&p) {
        return Err("不是 TZif 文件".to_string());
    }
    Ok(())
}

// ------------------------------------------------------------
// 快照 / 回滚
// ------------------------------------------------------------
pub struct TzSnapshot {
    dir: Option<PathBuf>,
    kind: &'static str,
    tz_existed: bool,
    old_tz: Option<String>,
}

impl TzSnapshot {
    pub fn capture() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("lt-tz-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let kind = localtime_kind();
        if kind != "missing" {
            copy_any(&localtime(), &dir.join("localtime"))?;
        }
        let tz_existed = tzfile().exists();
        if tz_existed {
            copy_any(&tzfile(), &dir.join("timezone"))?;
        }
        Ok(Self {
            dir: Some(dir),
            kind,
            tz_existed,
            old_tz: tz_current(),
        })
    }

    pub fn rollback(&mut self, d: &Distro) {
        if let Some(old) = &self.old_tz {
            if have_systemd() && tz_valid(old)
                && RealExec
                    .run(&cmd(["timedatectl", "set-timezone", old]))
                    .success()
                {
                    let _ = write_timezone_file(old, d);
                    self.cleanup();
                    return;
                }
        }
        let Some(dir) = self.dir.clone() else {
            return;
        };
        if self.kind != "missing" {
            let _ = std::fs::remove_file(localtime());
            let _ = copy_any(&dir.join("localtime"), &localtime());
        } else {
            let _ = std::fs::remove_file(localtime());
        }
        if self.tz_existed {
            let _ = copy_any(&dir.join("timezone"), &tzfile());
        } else {
            let _ = std::fs::remove_file(tzfile());
        }
        self.cleanup();
    }

    pub fn cleanup(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn copy_any(src: &Path, dst: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(src) {
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(src)?;
            let _ = std::fs::remove_file(dst);
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(());
        }
    }
    std::fs::copy(src, dst)?;
    Ok(())
}

// ------------------------------------------------------------
// 浏览
// ------------------------------------------------------------
pub fn region_label(r: &str) -> String {
    match r {
        "" => "其它".to_string(),
        "Africa" => "非洲".into(),
        "America" => "美洲".into(),
        "Antarctica" => "南极洲".into(),
        "Arctic" => "北极".into(),
        "Asia" => "亚洲".into(),
        "Atlantic" => "大西洋".into(),
        "Australia" => "澳大利亚".into(),
        "Etc" => "Etc（固定偏移）".into(),
        "Europe" => "欧洲".into(),
        "Indian" => "印度洋".into(),
        "Pacific" => "太平洋".into(),
        "US" | "Canada" | "Brazil" | "Chile" | "Mexico" => format!("{r}（旧式别名）"),
        other => other.to_string(),
    }
}

fn list_region_files(base: &Path, depth_limit: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                if !depth_limit {
                    stack.push(p);
                }
            } else if is_tzfile(&p) {
                if let Ok(rel) = p.strip_prefix(zoneinfo()) {
                    out.push(rel.display().to_string());
                }
            }
        }
    }
    out.sort();
    out
}

pub fn list_region(region: &str) -> Vec<String> {
    if region.is_empty() {
        // 顶层散装时区：只取一层
        return list_region_files(&zoneinfo(), true);
    }
    let base = zoneinfo().join(region);
    if !base.is_dir() {
        return Vec::new();
    }
    list_region_files(&base, false)
}

pub fn regions() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(zoneinfo()) {
        let mut dirs: Vec<String> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
            .collect();
        dirs.sort();
        out = dirs;
    }
    out.push(String::new()); // 顶层散装
    out
}

fn term_rows() -> usize {
    crate::tty::term_rows()
}

/// 分页菜单。返回 Some(下标)，None 表示放弃。
fn menu_paged(out: &mut impl Write, title: &str, zones: &[String]) -> Option<usize> {
    let total = zones.len();
    let rows = term_rows();
    let mut per = rows.saturating_sub(16);
    per = per.clamp(8, 40);
    let pages = total.div_ceil(per).max(1);
    let mut page = 0usize;
    let mut err = String::new();

    loop {
        ui::clear(out);
        ui::banner(out, &crate::sys::distro::detect());
        ui::title(
            out,
            &format!("{title}（第 {}/{} 页 · 共 {total} 项）", page + 1, pages),
        );
        if !err.is_empty() {
            let _ = writeln!(out, " {}\n", ui::colored("31", &err));
            err.clear();
        }
        let start = page * per;
        let end = (start + per).min(total);
        for (i, z) in zones.iter().enumerate().take(end).skip(start) {
            let _ = writeln!(out, " {}{:>3}) {}", ui::colored("1;36", ""), i + 1, z);
        }
        let _ = write!(out, "\n ");
        if page > 0 {
            let _ = write!(out, "{} 上一页  ", ui::dim("n)"));
        }
        if page + 1 < pages {
            let _ = write!(out, "{} 下一页  ", ui::dim("p)"));
        }
        let _ = writeln!(out, "{} 放弃\n", ui::dim("q)"));
        let _ = write!(
            out,
            "{} {}[1-{}]: ",
            ui::colored("1;33", "请输入序号"),
            ui::dim(""),
            total
        );
        let _ = out.flush();

        let Some(input) = crate::tty::read_line() else {
            let _ = writeln!(out);
            return None;
        };
        let input = input.trim();
        match input {
            "q" | "Q" => return None,
            "n" | "N" => {
                if page + 1 < pages {
                    page += 1;
                }
                continue;
            }
            "p" | "P" => {
                page = page.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        if let Ok(n) = input.parse::<usize>() {
            if n >= 1 && n <= total {
                return Some(n - 1);
            }
        }
        err = "无效输入，请输入序号或用 n / p / q".to_string();
    }
}

/// 按地区浏览。结果写入返回值（None 表示放弃）。
pub fn browse(out: &mut impl Write, d: &Distro) -> Option<String> {
    let mut labels: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for r in regions() {
        let n = list_region(&r).len();
        if n == 0 {
            continue;
        }
        labels.push(format!("{}|{} 个", region_label(&r), n));
        names.push(r);
    }
    ui::screen(out, d);
    if labels.is_empty() {
        log::warn(&format!(
            "{} 下没有找到可用的时区，可能需要安装 tzdata。",
            zoneinfo().display()
        ));
        return None;
    }
    let refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
    let idx = ui::menu(out, "选择地区", &refs, "← 返回")?;
    let region = &names[idx];
    let zones = list_region(region);
    if zones.is_empty() {
        return None;
    }
    let choice = menu_paged(out, &format!("时区 · {}", region_label(region)), &zones)?;
    Some(zones[choice].clone())
}

// ------------------------------------------------------------
// 界面
// ------------------------------------------------------------
pub fn set_tz_ui(d: &Distro) {
    let mut out = std::io::stdout();
    let cur = tz_current();

    let mut zones: Vec<String> = Vec::new();
    let mut items: Vec<String> = Vec::new();
    for (tz, note) in ZONE_LIST {
        if !tz_valid(tz) {
            continue;
        }
        items.push(format!("{tz}|{note}  UTC{}", tz_offset(tz)));
        zones.push((*tz).to_string());
    }
    let browse_idx = zones.len();
    items.push("按地区浏览全部时区|按地区分组，分页显示".into());
    let custom_idx = browse_idx + 1;
    items.push("手动输入时区名|如 America/New_York、Europe/Berlin".into());

    ui::title(&mut out, "设置时区");
    if let Some(c) = &cur {
        ui::kv(&mut out, "当前时区", &tz_label(c));
    } else {
        ui::kv(&mut out, "当前时区", "读不出名字");
    }
    if !zoneinfo().is_dir() {
        log::warn(&format!(
            "{} 不存在，需要先安装 tzdata 才能设置时区。",
            zoneinfo().display()
        ));
        return;
    }

    let refs: Vec<&str> = items.iter().map(|s| s.as_str()).collect();
    let Some(choice) = ui::menu(&mut out, "选择时区", &refs, "← 放弃修改") else {
        return;
    };

    let tz = if choice == browse_idx {
        match browse(&mut out, d) {
            Some(t) => t,
            None => return,
        }
    } else if choice == custom_idx {
        ui::title(&mut out, "手动输入时区名");
        let _ = writeln!(
            out,
            "  {}\n",
            ui::dim(&format!(
                "时区名形如 地区/城市，可用 ls {}/地区 查看",
                zoneinfo().display()
            ))
        );
        loop {
            let Some(s) = ui::ask("时区名（直接回车放弃）", "") else {
                log::info("输入中断，已取消。");
                return;
            };
            let tz: String = s.chars().filter(|c| !c.is_whitespace()).collect();
            if tz.is_empty() {
                log::info("未输入，已取消。");
                return;
            }
            if tz_valid(&tz) {
                break tz;
            }
            log::warn(&format!("「{tz}」不是有效的时区名"));
            tz_hint(&tz);
        }
    } else {
        zones[choice].clone()
    };

    change(&mut out, d, &tz);
}

fn change(out: &mut impl Write, d: &Distro, tz: &str) {
    ui::title(out, "切换时区");
    if !tz_valid(tz) {
        log::err(&format!("「{tz}」不是有效的时区名，未做任何修改。"));
        tz_hint(tz);
        return;
    }
    let cur = tz_current();
    if cur.as_deref() == Some(tz) {
        log::info(&format!("当前时区已经是 {tz}，无需修改。"));
        return;
    }

    ui::title(out, "确认变更");
    ui::section(out, "时区");
    match &cur {
        Some(c) => ui::kv(out, "当前", &tz_label(c)),
        None => ui::kv(out, "当前", "读不出名字"),
    }
    ui::kv(out, "改为", &tz_label(tz));

    ui::section(out, "将写入");
    if have_systemd() {
        ui::kv(out, "方式", "timedatectl set-timezone");
    } else {
        ui::kv(out, "方式", "直接写文件（未运行 systemd）");
    }
    ui::kv(
        out,
        &localtime().display().to_string(),
        &format!("符号链接 → {}", zoneinfo().join(tz).display()),
    );
    ui::kv(out, &tzfile().display().to_string(), tz);

    ui::section(out, "将备份（仅失败回滚用，成功后删除）");
    match localtime_kind() {
        "symlink" => ui::kv(
            out,
            &localtime().display().to_string(),
            &format!(
                "记下链接目标 → {}",
                std::fs::read_link(localtime())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
        ),
        "copy" => ui::kv(
            out,
            &localtime().display().to_string(),
            "整份复制到临时目录（二进制，不能存内存）",
        ),
        _ => {
            let _ = writeln!(
                out,
                "  {}",
                ui::dim(&format!("{} 不存在，无需备份", localtime().display()))
            );
        }
    }
    if tzfile().exists() {
        ui::kv(out, &tzfile().display().to_string(), "整份复制到临时目录");
    } else {
        let _ = writeln!(
            out,
            "  {}",
            ui::dim(&format!(
                "{} 不存在，无需备份（回滚时会删掉它）",
                tzfile().display()
            ))
        );
    }

    ui::section(out, "不受影响");
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("不会删除或清空任何目录，不卸载任何软件包")
    );
    if rtc_is_local() {
        println!();
        log::warn("硬件时钟当前按「本地时间」解释（/etc/adjtime 为 LOCAL，或 LocalRTC=yes）。");
        log::warn("这种配置下改时区会连带改变 RTC 数值的含义，重启后系统时钟可能跳变。");
        log::info("建议先执行: timedatectl set-local-rtc 0（把硬件时钟改回 UTC）");
    } else {
        let _ = writeln!(out, "  {}", ui::dim("硬件时钟与 /etc/adjtime 一律不动"));
    }

    println!();
    if !ui::confirm("确认切换时区?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    ui::title(out, "执行变更");
    if localtime_mounted() {
        log::err(&format!(
            "{} 是被挂载进来的，容器内改它等于改宿主机的时区。",
            localtime().display()
        ));
        log::info("请在宿主机上设置时区，或用 -e TZ=Asia/Shanghai 给容器单独指定。");
        return;
    }

    let mut snap = match TzSnapshot::capture() {
        Ok(s) => s,
        Err(e) => {
            log::err(&format!("无法备份现有配置，为安全起见不做任何修改: {e}"));
            return;
        }
    };

    if let Err(e) = apply_tz(tz, d) {
        log::err(&format!("写入失败，正在回滚... ({e})"));
        snap.rollback(d);
        log::info("已恢复到变更前的状态。");
        return;
    }
    log::ok("已写入");

    if let Err(why) = verify_tz(tz) {
        log::err(&format!("验证未通过（{why}），正在回滚..."));
        snap.rollback(d);
        let after = tz_current().unwrap_or_default();
        if Some(&after) == cur.as_ref() {
            log::ok(&format!("已恢复到变更前的时区 {}", cur.unwrap_or_default()));
        } else {
            log::err(&format!(
                "回滚后读到 {after}，请手动检查 {}",
                localtime().display()
            ));
        }
        return;
    }

    snap.cleanup();
    log::ok(&format!("时区已切换为 {tz}"));

    ui::section(out, "当前时间");
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );
    let _ = writeln!(
        out,
        "  UTC 时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S")
    );
    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("若某个程序自带 TZ 环境变量，它仍按自己的时区走，不受这里影响。")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tzdata_available() -> bool {
        Path::new("/usr/share/zoneinfo/Asia/Shanghai").is_file()
    }

    #[test]
    fn rejects_traversal_and_metadata() {
        assert!(!tz_valid("../../etc/passwd"));
        assert!(!tz_valid("zone.tab"));
        assert!(!tz_valid("tzdata.zi"));
        assert!(!tz_valid(""));
        assert!(!tz_valid("Asia"));
    }

    #[test]
    fn rejects_trap_names() {
        assert!(!tz_valid("localtime"));
        assert!(!tz_valid("posixrules"));
        assert!(!tz_valid("Factory"));
        assert!(!tz_valid("right/UTC"));
        assert!(!tz_valid("posix/UTC"));
    }

    #[test]
    fn accepts_real_zones() {
        if !tzdata_available() {
            return;
        }
        assert!(tz_valid("Asia/Shanghai"));
        assert!(tz_valid("UTC") || tz_valid("Etc/UTC"));
        assert!(tz_valid("America/New_York"));
    }

    #[test]
    fn offset_is_computed() {
        if !tzdata_available() {
            return;
        }
        assert_eq!(tz_offset("Asia/Shanghai"), "+0800");
        assert_eq!(tz_offset("UTC"), "+0000");
    }

    #[test]
    fn region_listing_recurses() {
        if !tzdata_available() {
            return;
        }
        let list = list_region("America");
        assert!(list.iter().any(|z| z == "America/New_York"));
        assert!(list.iter().any(|z| z == "America/Argentina/Buenos_Aires"));
    }

    #[test]
    fn top_level_zone_listing() {
        if !tzdata_available() {
            return;
        }
        let list = list_region("");
        assert!(list.iter().any(|z| z == "UTC" || z == "GMT"));
    }
}
