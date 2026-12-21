//! NTP 自动校时（systemd-timesyncd，固定 Cloudflare + Google）。
//!
//! chrony / ntpd 等视为冲突服务直接卸载，不提供「通用 NTP 后端」分支。

use crate::error::Result;
use crate::log;
use crate::snapshot::FileSnapshot;
use crate::sys::distro::{Distro, Family};
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::sys::fs;
use crate::ui;
use crate::watchdog::{self, Watchdog};
use std::io::Write;
use std::path::{Path, PathBuf};

const WATCHDOG_UNIT: &str = "vansour-timesyncd-rollback";
const WATCHDOG_DELAY: u64 = 120;
const WAIT_SYNC: u64 = 15;

/// 只写域名，不写 IP：由 timesyncd 经系统当前 DNS 解析。
pub const SERVERS: &[&str] = &["time.cloudflare.com", "time.google.com"];

const CONFLICT_UNITS: &[&str] = &["chrony", "chronyd", "ntpd", "ntpsec", "openntpd", "ntpdate"];
const CONFLICT_PKGS_DEB: &[&str] = &["chrony", "ntp", "ntpsec", "openntpd", "ntpdate"];
const CONFLICT_PKGS_RHEL: &[&str] = &["chrony", "ntp", "ntpsec", "openntpd", "ntpdate"];
const PURGE_FORBIDDEN: &[&str] = crate::sys::pkg::PURGE_FORBIDDEN;

fn env_path(key: &str, default: &str) -> PathBuf {
    PathBuf::from(std::env::var(key).unwrap_or_else(|_| default.to_string()))
}

fn main_conf() -> PathBuf {
    env_path("TIME_TSYNC_MAIN_CONF", "/etc/systemd/timesyncd.conf")
}
fn dropin_dir() -> PathBuf {
    env_path("TIME_TSYNC_DROPIN_DIR", "/etc/systemd/timesyncd.conf.d")
}
fn our_dropin() -> PathBuf {
    std::env::var("TIME_TSYNC_OUR_DROPIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dropin_dir().join("99-vansour-timesyncd.conf"))
}

/// 「本工具已接管」：主配置不存在，且我们自己的 drop-in 存在。
/// 顺序无关，两个条件缺一都不能认定为本工具配置的结果。
pub fn taken_over(main_conf_exists: bool, our_dropin_exists: bool) -> bool {
    !main_conf_exists && our_dropin_exists
}
fn state_dir() -> PathBuf {
    env_path("TIME_TSYNC_STATE_DIR", "/run/vansour-timesyncd")
}
fn watchdog_delay() -> u64 {
    std::env::var("TIME_TSYNC_WATCHDOG_DELAY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(WATCHDOG_DELAY)
}
fn wait_sync_secs() -> u64 {
    std::env::var("TIME_TSYNC_WAIT_SYNC")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(WAIT_SYNC)
}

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

fn unit_installed(u: &str) -> bool {
    [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
    ]
    .iter()
    .any(|d| Path::new(&format!("{d}/{u}.service")).is_file())
}

fn tsync_installed() -> bool {
    unit_installed("systemd-timesyncd")
}

fn tsync_active() -> bool {
    crate::sys::have_cmd("systemctl")
        && std::process::Command::new("systemctl")
            .args(["is-active", "--quiet", "systemd-timesyncd"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

fn ntp_enabled() -> bool {
    td_get("NTP").as_deref() == Some("yes")
}

/// 当前在跟谁同步。服务没跑就返回空 —— show-timesync 会经 D-Bus 拉起服务。
fn current_server() -> String {
    if !tsync_active() || !crate::sys::have_cmd("timeout") {
        return String::new();
    }
    let r = RealExec.capture(&cmd([
        "timeout",
        "3",
        "timedatectl",
        "show-timesync",
        "--property=ServerName",
        "--value",
    ]));
    r.stdout.trim().to_string()
}

fn ours_servers() -> String {
    let Ok(text) = std::fs::read_to_string(our_dropin()) else {
        return String::new();
    };
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("NTP="))
        .next_back()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn port123_holders() -> Vec<String> {
    if !crate::sys::have_cmd("ss") {
        return Vec::new();
    }
    let r = RealExec.capture(&cmd(["ss", "-Hlnup", "sport = :123"]));
    let mut out = Vec::new();
    for line in r.stdout.lines() {
        if line.contains("systemd-timesyn") {
            continue;
        }
        if let Some(pos) = line.find("users:((") {
            let name = line[pos + 8..].split('"').nth(1).unwrap_or("");
            if !name.is_empty() && !out.iter().any(|x: &String| x == name) {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out
}

fn conflict_units() -> Vec<String> {
    CONFLICT_UNITS
        .iter()
        .filter(|u| unit_installed(u))
        .map(|u| u.to_string())
        .collect()
}

fn conflict_pkgs(d: &Distro) -> Vec<String> {
    let list: &[&str] = match d.family {
        Family::Debian => CONFLICT_PKGS_DEB,
        Family::Rhel => CONFLICT_PKGS_RHEL,
        _ => return Vec::new(),
    };
    list.iter()
        .filter(|p| match d.family {
            Family::Debian => RealExec
                .capture(&cmd(["dpkg-query", "-W", "-f=${Status}", p]))
                .stdout
                .contains("install ok installed"),
            Family::Rhel => RealExec.capture(&cmd(["rpm", "-q", p])).success(),
            _ => false,
        })
        .map(|p| p.to_string())
        .collect()
}

// ------------------------------------------------------------
// 写入 / 验证
// ------------------------------------------------------------
pub fn render_dropin(servers: &[&str]) -> String {
    // 空 NTP= 是必需的：NTP= 在 systemd 里是追加语义，
    // 不先清空的话主配置里原有的地址会并进来、被优先尝试。
    format!(
        "# 由 Linux 一键配置脚本生成，请勿手工编辑\n\
# 生成方式: 「systemd-timesyncd → 启用 systemd-timesyncd」\n\
[Time]\n\
NTP=\n\
NTP={}\n\
FallbackNTP=\n",
        servers.join(" ")
    )
}

fn verify() -> std::result::Result<(), String> {
    if !tsync_active() {
        return Err("systemd-timesyncd 没有在运行".to_string());
    }
    if !ntp_enabled() {
        return Err("NTP 自动校时开关未打开".to_string());
    }
    let Ok(text) = std::fs::read_to_string(our_dropin()) else {
        return Err(format!("{} 不存在", our_dropin().display()));
    };
    for s in SERVERS {
        if !text.contains(s) {
            return Err(format!("{} 里没有 {s}", our_dropin().display()));
        }
    }
    Ok(())
}

fn wait_sync() -> bool {
    let secs = wait_sync_secs();
    if secs == 0 {
        return false;
    }
    for _ in 0..secs {
        if td_get("NTPSynchronized").as_deref() == Some("yes") {
            println!();
            return true;
        }
        print!(".");
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    println!();
    false
}

// ------------------------------------------------------------
// 快照 / 回滚
// ------------------------------------------------------------
fn snapshot(dir: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    fs::ensure_dir(dir, 0o700)?;

    let mut victims = vec![main_conf(), our_dropin()];
    if let Ok(entries) = std::fs::read_dir(dropin_dir()) {
        let mut extra: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && *p != our_dropin())
            .collect();
        extra.sort();
        victims.extend(extra);
    }
    let refs: Vec<&Path> = victims.iter().map(|p| p.as_path()).collect();
    let mut snap = FileSnapshot::new(&dir.join("conf"))?;
    snap.capture(&refs)?;

    let enabled = RealExec.capture(&cmd(["systemctl", "is-enabled", "systemd-timesyncd"]));
    let enabled = if enabled.stdout.trim().is_empty() {
        "disabled"
    } else {
        enabled.stdout.trim()
    };
    std::fs::write(dir.join("was_enabled"), format!("{enabled}\n"))?;
    std::fs::write(
        dir.join("was_active"),
        if tsync_active() { "1\n" } else { "0\n" },
    )?;
    std::fs::write(
        dir.join("ntp_was_enabled"),
        format!("{}\n", td_get("NTP").unwrap_or_else(|| "unknown".into())),
    )?;

    let mut units = String::new();
    for u in CONFLICT_UNITS {
        let r = RealExec.capture(&cmd(["systemctl", "is-enabled", &format!("{u}.service")]));
        let s = if r.stdout.trim().is_empty() {
            "not-found"
        } else {
            r.stdout.trim()
        };
        units.push_str(&format!("{u} {s}\n"));
    }
    std::fs::write(dir.join("units"), units)?;

    let d = crate::sys::distro::detect();
    let base = conflict_pkgs(&d);
    let mut names = base.clone();
    if !base.is_empty() {
        let refs: Vec<&str> = base.iter().map(|s| s.as_str()).collect();
        for r in crate::sys::pkg::remove_simulate(&RealExec, &d, &refs) {
            if !r.is_empty() && !names.contains(&r) {
                names.push(r);
            }
        }
    }
    let mut packages = String::new();
    for n in &names {
        match d.family {
            Family::Debian => {
                let v = RealExec
                    .capture(&cmd(["dpkg-query", "-W", "-f=${Version}", n]))
                    .stdout;
                if !v.trim().is_empty() {
                    packages.push_str(&format!("{n}={}\n", v.trim()));
                }
            }
            Family::Rhel => {
                let v = RealExec
                    .capture(&cmd(["rpm", "-q", "--qf", "%{VERSION}-%{RELEASE}", n]))
                    .stdout;
                if !v.trim().is_empty() && !v.contains("not installed") {
                    packages.push_str(&format!("{n}={}\n", v.trim()));
                }
            }
            _ => {}
        }
    }
    std::fs::write(dir.join("packages"), packages)?;
    Ok(())
}

pub fn rollback_from(dir: &Path) -> Result<()> {
    rollback(dir)
}

fn rollback(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        log::warn(&format!("找不到现场快照 {}，无法自动回滚。", dir.display()));
        crate::bail!("快照不存在");
    }
    log::info("正在回滚到迁移前的状态...");

    if let Ok(manifest) = std::fs::read_to_string(dir.join("conf/items")) {
        let mut items = Vec::new();
        for line in manifest.lines() {
            let mut it = line.splitn(3, '\t');
            if let (Some(_), Some(existed), Some(path)) = (it.next(), it.next(), it.next()) {
                items.push((PathBuf::from(path), existed == "1"));
            }
        }
        FileSnapshot::from_parts(dir.join("conf"), items).restore()?;
    }

    let d = crate::sys::distro::detect();
    let packages = std::fs::read_to_string(dir.join("packages")).unwrap_or_default();
    let specs: Vec<String> = packages
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|s| s.to_string())
        .collect();
    if !specs.is_empty() {
        log::info(&format!("重新安装 {} 个软件包...", specs.len()));
        match d.family {
            Family::Debian => {
                let mut a = cmd(["apt-get", "install", "-y", "--allow-downgrades", "--"]);
                a.extend(specs.iter().cloned());
                let _ = RealExec.run(&a);
            }
            Family::Rhel => {
                let names: Vec<String> = specs
                    .iter()
                    .map(|s| s.split('=').next().unwrap_or(s).to_string())
                    .collect();
                let mut a = cmd(["dnf", "install", "-y", "--"]);
                a.extend(names);
                let _ = RealExec.run(&a);
            }
            _ => {}
        }
    }

    if let Ok(text) = std::fs::read_to_string(dir.join("units")) {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let (Some(u), Some(state)) = (it.next(), it.next()) else {
                continue;
            };
            if state == "not-found" {
                continue;
            }
            let unit = format!("{u}.service");
            systemctl(&["unmask", &unit]);
            match state {
                "enabled" => {
                    systemctl(&["enable", &unit]);
                    systemctl(&["start", &unit]);
                }
                "masked" => systemctl(&["mask", &unit]),
                _ => systemctl(&["disable", &unit]),
            }
        }
    }

    if let Ok(s) = std::fs::read_to_string(dir.join("was_enabled")) {
        match s.trim() {
            "enabled" => systemctl(&["enable", "systemd-timesyncd"]),
            "masked" => systemctl(&["mask", "systemd-timesyncd"]),
            _ => systemctl(&["disable", "systemd-timesyncd"]),
        }
    }
    let was_active = std::fs::read_to_string(dir.join("was_active"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if was_active {
        systemctl(&["restart", "systemd-timesyncd"]);
    } else {
        systemctl(&["stop", "systemd-timesyncd"]);
    }
    if let Ok(s) = std::fs::read_to_string(dir.join("ntp_was_enabled")) {
        match s.trim() {
            "yes" => {
                let _ = RealExec.run(&cmd(["timedatectl", "set-ntp", "true"]));
            }
            "no" => {
                let _ = RealExec.run(&cmd(["timedatectl", "set-ntp", "false"]));
            }
            _ => {}
        }
    }

    let _ = std::fs::remove_dir_all(dir);
    log::ok("回滚完成。");
    Ok(())
}

fn systemctl(args: &[&str]) {
    let _ = std::process::Command::new("systemctl")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

// ------------------------------------------------------------
// 界面
// ------------------------------------------------------------
pub fn status(out: &mut impl Write) {
    ui::section(out, "NTP 自动校时（固定 Cloudflare + Google）");
    ui::section(out, "服务");
    if tsync_installed() {
        if tsync_active() {
            ui::kv(out, "systemd-timesyncd", "运行中");
        } else {
            ui::kv(out, "systemd-timesyncd", "已安装，未运行");
        }
    } else {
        ui::kv(out, "systemd-timesyncd", "未安装");
    }
    if have_systemd() {
        let r = RealExec.capture(&cmd(["systemctl", "is-enabled", "systemd-timesyncd"]));
        let v = if r.stdout.trim().is_empty() {
            "未知"
        } else {
            r.stdout.trim()
        };
        ui::kv(out, "开机自启", v);
        ui::kv(
            out,
            "NTP 已启用",
            &td_get("NTP").unwrap_or_else(|| "未知".into()),
        );
        ui::kv(
            out,
            "已同步",
            &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
        );
    } else {
        ui::kv(out, "systemd", "未运行");
    }

    ui::section(out, "上游（本工具配置）");
    let ours = ours_servers();
    if ours.is_empty() {
        ui::kv(
            out,
            "服务器",
            "本工具未配置（启用后写死 Cloudflare + Google）",
        );
    } else {
        ui::kv(out, "服务器", &ours);
    }
    let cur = current_server();
    if !cur.is_empty() {
        ui::kv(out, "正在使用", &cur);
    }

    ui::section(out, "冲突的校时服务");
    let units = conflict_units();
    let holders = port123_holders();
    if units.is_empty() && holders.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    } else {
        for u in &units {
            let st = RealExec
                .capture(&cmd(["systemctl", "is-active", &format!("{u}.service")]))
                .stdout;
            let st = if st.trim().is_empty() {
                "unknown"
            } else {
                st.trim()
            };
            let _ = writeln!(out, "  {} {}（{}）", ui::colored("33", "!"), u, st);
        }
        if !holders.is_empty() {
            let _ = writeln!(
                out,
                "  {} 123 端口被占用: {}",
                ui::colored("33", "!"),
                holders.join(" ")
            );
        }
    }

    ui::section(out, "启用时将被清空的配置");
    let mut found = false;
    if main_conf().exists() {
        found = true;
        let _ = writeln!(
            out,
            "  {} {}",
            ui::colored("31", "-"),
            main_conf().display()
        );
    }
    if let Ok(entries) = std::fs::read_dir(dropin_dir()) {
        for e in entries.flatten() {
            if e.path().is_file() {
                found = true;
                let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), e.path().display());
            }
        }
    }
    if !found {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    }
}

fn show_sync_result(out: &mut impl Write) {
    ui::section(out, "校时状态");
    ui::kv(
        out,
        "NTP 已启用",
        &td_get("NTP").unwrap_or_else(|| "未知".into()),
    );
    ui::kv(
        out,
        "已同步",
        &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
    );
    let srv = current_server();
    ui::kv(
        out,
        "正在使用",
        if srv.is_empty() { "未连接" } else { &srv },
    );

    ui::section(out, "本工具写入的配置");
    match std::fs::read_to_string(our_dropin()) {
        Ok(text) => {
            for line in text.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let _ = writeln!(out, "  {line}");
            }
        }
        Err(_) => {
            let _ = writeln!(out, "  {}", ui::dim("文件不存在"));
        }
    }

    ui::section(out, "当前时间");
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );
    let _ = writeln!(
        out,
        "  UTC 时间 {}",
        crate::modules::system::now_utc("%Y-%m-%d %H:%M:%S")
    );
}

pub fn enable(d: &Distro) {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();

    if !have_systemd() {
        log::err("当前系统没有运行 systemd，无法使用 systemd-timesyncd。");
        log::info("非 systemd 系统请用 chrony / openntpd 这类独立校时服务。");
        return;
    }

    // 已经是目标状态就不折腾
    if tsync_active()
        && ntp_enabled()
        && taken_over(main_conf().exists(), our_dropin().exists())
        && ours_servers() == SERVERS.join(" ")
    {
        log::info(&format!(
            "systemd-timesyncd 已在运行，NTP 已启用，服务器已固定为 {}。",
            SERVERS.join(" ")
        ));
        log::info("无需重复启用。");
        return;
    }

    let units = conflict_units();
    let pkgs = conflict_pkgs(d);
    let removal = if pkgs.is_empty() {
        String::new()
    } else {
        let refs: Vec<&str> = pkgs.iter().map(|s| s.as_str()).collect();
        crate::sys::pkg::remove_simulate(&RealExec, d, &refs).join("\n")
    };
    if let Some(bad) = crate::sys::pkg::purge_guard(&removal, PURGE_FORBIDDEN) {
        log::err(&format!(
            "卸载预览里包含关键包「{bad}」，已中止，未做任何修改。"
        ));
        for l in removal.lines() {
            let _ = writeln!(out, "    {l}");
        }
        return;
    }

    let holders = port123_holders();
    if !holders.is_empty() {
        log::warn(&format!("123 端口被这些程序占用: {}", holders.join(" ")));
    }

    ui::title(&mut out, "启用 systemd-timesyncd · 确认");
    ui::section(&mut out, "当前状态");
    ui::kv(
        &mut out,
        "服务",
        if tsync_active() {
            "运行中"
        } else {
            "未运行"
        },
    );
    ui::kv(
        &mut out,
        "NTP 已启用",
        &td_get("NTP").unwrap_or_else(|| "未知".into()),
    );
    ui::kv(
        &mut out,
        "已同步",
        &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
    );

    ui::section(&mut out, "将写入的上游（固定）");
    for s in SERVERS {
        let _ = writeln!(out, "  {}", ui::colored("1;36", s));
    }
    ui::kv(&mut out, "文件", &our_dropin().display().to_string());

    ui::section(&mut out, "将删除的配置（全新部署）");
    let mut found_conf = false;
    if main_conf().exists() {
        found_conf = true;
        let _ = writeln!(
            out,
            "  {} {}",
            ui::colored("31", "-"),
            main_conf().display()
        );
    }
    if let Ok(entries) = std::fs::read_dir(dropin_dir()) {
        for e in entries.flatten() {
            if e.path().is_file() {
                found_conf = true;
                let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), e.path().display());
            }
        }
    }
    if !found_conf {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    }
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("原有的服务器设置不会保留，全部换成下面这两台")
    );

    if !units.is_empty() || !pkgs.is_empty() {
        ui::section(&mut out, "将停止并卸载的冲突服务");
        for u in &units {
            let _ = writeln!(out, "  {} {}.service", ui::colored("31", "-"), u);
        }
        if !pkgs.is_empty() {
            println!();
            ui::section(&mut out, "将卸载的软件包（含连带依赖）");
            for l in removal.lines() {
                let _ = writeln!(out, "  {l}");
            }
        }
    }

    ui::section(&mut out, "将执行");
    let _ = writeln!(out, "  1. 写入固定服务器到 {}", our_dropin().display());
    let _ = writeln!(out, "  2. 启用并启动 systemd-timesyncd");
    let _ = writeln!(
        out,
        "  3. 打开 NTP 自动校时开关（timedatectl set-ntp true）"
    );
    let _ = writeln!(out, "  4. 验证服务与开关，失败自动回滚");

    ui::section(&mut out, "不会改动");
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("不修改时区、不修改系统时间、不动硬件时钟")
    );
    let _ = writeln!(out, "  {}", ui::dim("不卸载任何与校时无关的软件包"));
    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("首次同步需要出站 UDP 123；被挡时不影响配置生效。")
    );

    println!();
    if !ui::confirm("确认启用?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    let dir = state_dir();
    ui::title(&mut out, "启用 systemd-timesyncd · 执行");
    if let Err(e) = snapshot(&dir) {
        log::err(&format!("无法保存现场快照，为安全起见不做任何修改: {e}"));
        return;
    }
    log::ok(&format!("现场已保存到 {}", dir.display()));

    if !watchdog::systemd_available() {
        log::err("systemd 不可用，无法启动自动回滚看门狗，为避免失联不做任何修改。");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let wd = Watchdog::new(
        "time-ntp",
        &std::env::var("TIME_TSYNC_WATCHDOG_UNIT").unwrap_or_else(|_| WATCHDOG_UNIT.into()),
        watchdog_delay(),
        &dir,
    );
    if let Err(e) = wd.arm() {
        log::err(&format!("{e}"));
        let _ = wd.cleanup();
        return;
    }

    if !tsync_installed() {
        ui::section(&mut out, "安装 systemd-timesyncd");
        let _ = crate::sys::pkg::refresh(&RealExec, d);
        let _ = crate::sys::pkg::install(&RealExec, d, &["systemd-timesyncd"]);
        if !tsync_installed() {
            log::err("未找到 systemd-timesyncd 服务单元，无法继续，正在回滚...");
            wd.disarm();
            let _ = rollback(&dir);
            return;
        }
        log::ok("已安装 systemd-timesyncd");
    }

    ui::section(&mut out, "清空并写入配置");
    let _ = std::fs::remove_file(main_conf());
    let _ = fs::clear_dir_keep(&dropin_dir(), None);
    log::ok(&format!(
        "已清空 {} 与 {}",
        main_conf().display(),
        dropin_dir().display()
    ));

    if let Err(e) = fs::install_keep_mode(&our_dropin(), render_dropin(SERVERS).as_bytes()) {
        log::err(&format!(
            "写入 {} 失败，正在回滚... ({e})",
            our_dropin().display()
        ));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok(&format!("已写入服务器: {}", SERVERS.join(" ")));

    ui::section(&mut out, "启动服务");
    systemctl(&["enable", "systemd-timesyncd"]);
    if !std::process::Command::new("systemctl")
        .args(["restart", "systemd-timesyncd"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        log::err("启动 systemd-timesyncd 失败，正在回滚...");
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }

    // timedated 缓存了系统上的校时服务列表，刚装好的包它不知道，
    // 于是 set-ntp 会直接返回 "NTP not supported"。重启它让它重扫。
    if td_get("NTP").as_deref() != Some("yes") {
        systemctl(&["restart", "systemd-timedated"]);
    }
    if !RealExec
        .run(&cmd(["timedatectl", "set-ntp", "true"]))
        .success()
    {
        log::warn("timedatectl set-ntp 失败，改用直接启用服务...");
        if !std::process::Command::new("systemctl")
            .args(["enable", "--now", "systemd-timesyncd"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            log::err("启用校时失败，正在回滚...");
            wd.disarm();
            let _ = rollback(&dir);
            return;
        }
    }

    ui::section(&mut out, "验证");
    for _ in 0..20 {
        if ntp_enabled() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if let Err(why) = verify() {
        log::err(&format!("验证未通过（{why}），正在回滚..."));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok(&format!("配置已生效，服务器固定为 {}。", SERVERS.join(" ")));

    print!(
        "\n  {}等待首次同步（最多 {} 秒）",
        ui::dim(""),
        wait_sync_secs()
    );
    if wait_sync() {
        log::ok("系统时钟已同步。");
    } else {
        log::warn(&format!(
            "等待 {} 秒仍未同步，这不代表配置失败。",
            wait_sync_secs()
        ));
        log::info("常见原因: 出站 UDP 123 被挡、网络不通、或首次同步尚未完成。");
    }

    if !units.is_empty() || !pkgs.is_empty() {
        ui::section(&mut out, "移除冲突服务");
        for u in &units {
            if std::process::Command::new("systemctl")
                .args(["stop", &format!("{u}.service")])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
            {
                log::ok(&format!("已停止 {u}"));
            }
            systemctl(&["disable", &format!("{u}.service")]);
        }
        if !pkgs.is_empty() {
            let ok = match d.family {
                Family::Debian => {
                    let mut a = cmd(["apt-get", "remove", "-y", "--"]);
                    a.extend(pkgs.iter().cloned());
                    RealExec.run(&a).success()
                }
                Family::Rhel => {
                    let mut a = cmd(["dnf", "remove", "-y", "--"]);
                    a.extend(pkgs.iter().cloned());
                    RealExec.run(&a).success()
                }
                _ => {
                    log::warn(&format!(
                        "当前发行版不支持自动卸载，请手动移除: {}",
                        pkgs.join(" ")
                    ));
                    true
                }
            };
            if !ok {
                log::err("卸载失败，正在回滚...");
                wd.disarm();
                let _ = rollback(&dir);
                return;
            }
            log::ok(&format!("已卸载: {}", pkgs.join(" ")));
        }

        if let Err(post) = verify() {
            log::err(&format!("卸载冲突服务后验证失败（{post}），正在回滚..."));
            wd.disarm();
            let _ = rollback(&dir);
            return;
        }
        log::ok("卸载后复验通过。");
    }

    show_sync_result(&mut out);
    ui::section(&mut out, "确认校时");
    println!();
    log::warn("以上为应用后的实际状态，核对无误后确认。");
    log::warn(&format!(
        "若 {} 秒内没有回来确认，将自动回滚。",
        watchdog_delay()
    ));
    println!();
    if ui::confirm("校时是否正常？", true) {
        let _ = wd.confirm();
        let _ = wd.cleanup();
        log::ok("已确认，看门狗已撤销。");
    } else {
        log::info("正在立即回滚（不等看门狗）...");
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }

    ui::section(&mut out, "完成");
    ui::kv(&mut out, "服务器", &SERVERS.join(" "));
    ui::kv(&mut out, "配置", &our_dropin().display().to_string());
    ui::kv(
        &mut out,
        "NTP 已启用",
        &td_get("NTP").unwrap_or_else(|| "未知".into()),
    );
    ui::kv(
        &mut out,
        "已同步",
        &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
    );
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );
}

pub fn disable() {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();

    ui::title(&mut out, "关闭自动校时");
    if !have_systemd() {
        log::err("当前系统没有运行 systemd，无法使用 systemd-timesyncd。");
        return;
    }

    let ntp = td_get("NTP").unwrap_or_default();
    ui::section(&mut out, "当前状态");
    ui::kv(&mut out, "NTP 已启用", &ntp);
    ui::kv(
        &mut out,
        "校时服务",
        if tsync_installed() {
            "systemd-timesyncd"
        } else {
            "未安装"
        },
    );

    if ntp != "yes" {
        log::info("NTP 自动校时本来就是关闭的，无需操作。");
        return;
    }

    ui::section(&mut out, "将执行");
    let _ = writeln!(
        out,
        "  {} 停用并禁止开机自启 systemd-timesyncd",
        ui::colored("31", "-")
    );
    let _ = writeln!(out, "  {} 关闭 NTP 自动校时开关", ui::colored("31", "-"));

    ui::section(&mut out, "不会做的事");
    let _ = writeln!(out, "  {}", ui::dim("不卸载软件包"));
    let _ = writeln!(
        out,
        "  {}",
        ui::dim(&format!(
            "不改系统时区、不动 {}",
            crate::modules::time::tz::localtime().display()
        ))
    );
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("不修改系统时间（当前时间保持，只是不再自动校正）")
    );
    let _ = writeln!(
        out,
        "  {}",
        ui::dim(&format!(
            "不删除 {}（下次启用时继续沿用）",
            our_dropin().display()
        ))
    );

    println!();
    if !ui::confirm("确认关闭自动校时?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    ui::title(&mut out, "执行");
    let mut ntp = td_get("NTP").unwrap_or_default();
    if !RealExec
        .run(&cmd(["timedatectl", "set-ntp", "false"]))
        .success()
    {
        log::warn("timedatectl set-ntp false 失败，改用直接停用服务");
    }
    for _ in 0..10 {
        ntp = td_get("NTP").unwrap_or_default();
        if ntp == "no" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if ntp == "no" {
        systemctl(&["disable", "--now", "systemd-timesyncd"]);
        log::ok("NTP 自动校时已关闭，系统时间保持当前值不再自动校正。");
    } else {
        log::warn(&format!("NTP 状态仍是 {ntp}，可能没关干净。"));
        log::info("排查: systemctl status systemd-timesyncd.service");
    }
}

pub fn sync_now() -> i32 {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();

    ui::title(&mut out, "立即校时");
    if !have_systemd() || !tsync_installed() {
        ui::section(&mut out, "无可用的校时客户端");
        log::warn("systemd-timesyncd 未安装。");
        log::info("请先执行「开启自动校时」装上它，再回来用本功能。");
        return 1;
    }

    let before = now_epoch();
    ui::section(&mut out, "同步前");
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );
    let _ = writeln!(
        out,
        "  UTC 时间 {}",
        crate::modules::system::now_utc("%Y-%m-%d %H:%M:%S")
    );
    ui::kv(
        &mut out,
        "已同步",
        &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
    );

    ui::section(&mut out, "将执行");
    let _ = writeln!(
        out,
        "  {} 重启 systemd-timesyncd 触发同步",
        ui::colored("32", "*")
    );
    let _ = writeln!(
        out,
        "  {} 等待同步完成（最多 {} 秒）",
        ui::colored("32", "*"),
        wait_sync_secs()
    );

    ui::section(&mut out, "不受影响");
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("时区、NTP 开关状态、配置文件、软件包一律不动")
    );
    let _ = writeln!(
        out,
        "\n  {}",
        ui::dim("systemd-timesyncd 没有一次性同步模式，它按自己的节奏走，")
    );
    let _ = writeln!(
        out,
        "  {}",
        ui::dim("这里只是重启它并等一段时间，不保证立刻完成。")
    );

    println!();
    if !ui::confirm("确认立即校时?", true) {
        log::info("已取消，未做任何修改。");
        return 0;
    }

    ui::title(&mut out, "执行校时");
    let mut ok = false;
    if std::process::Command::new("systemctl")
        .args(["restart", "systemd-timesyncd"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        print!("  {}等待同步（最多 {} 秒）", ui::dim(""), wait_sync_secs());
        ok = wait_sync();
    } else {
        log::err("重启 systemd-timesyncd 失败。");
    }

    let after = now_epoch();
    ui::section(&mut out, "同步后");
    let _ = writeln!(
        out,
        "  本地时间 {}",
        crate::modules::system::now("%Y-%m-%d %H:%M:%S %Z")
    );
    let _ = writeln!(
        out,
        "  UTC 时间 {}",
        crate::modules::system::now_utc("%Y-%m-%d %H:%M:%S")
    );
    ui::kv(
        &mut out,
        "本次耗时",
        &format!("{} 秒", after.saturating_sub(before)),
    );
    ui::kv(
        &mut out,
        "已同步",
        &td_get("NTPSynchronized").unwrap_or_else(|| "未知".into()),
    );

    println!();
    if ok {
        log::ok("校时完成。");
        0
    } else {
        log::warn("未确认同步成功，详见上面的说明。");
        1
    }
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropin_clears_then_sets() {
        let s = render_dropin(&["a.example", "b.example"]);
        assert!(s.contains("[Time]"));
        assert!(s.contains("NTP=\nNTP=a.example b.example\n"));
        assert!(s.contains("FallbackNTP=\n"));
        // 必须先清空再追加，否则主配置里的地址会被优先尝试
        let empty_pos = s.find("NTP=\n").unwrap();
        let set_pos = s.find("NTP=a.example").unwrap();
        assert!(empty_pos < set_pos);
    }

    #[test]
    fn servers_are_domains_not_ips() {
        for s in SERVERS {
            assert!(!s.chars().next().unwrap().is_ascii_digit(), "{s}");
        }
    }

    #[test]
    fn conflict_lists_include_chrony() {
        assert!(CONFLICT_UNITS.contains(&"chrony"));
        assert!(CONFLICT_PKGS_DEB.contains(&"chrony"));
        assert!(CONFLICT_PKGS_RHEL.contains(&"chrony"));
    }
}

#[cfg(test)]
mod tests_takeover {
    use super::*;

    #[test]
    fn takeover_requires_both_conditions() {
        assert!(
            taken_over(false, true),
            "主配置不存在 + drop-in 存在 = 已接管"
        );
        assert!(!taken_over(true, true), "主配置还在，不能算接管");
        assert!(
            !taken_over(false, false),
            "没有本工具的 drop-in，不能算接管"
        );
        assert!(!taken_over(true, false));
    }
}
