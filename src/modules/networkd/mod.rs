//! 模块: systemd-networkd。
//!
//! 把系统从其它网络管理器迁移到 systemd-networkd，三层安全：
//!   1. 从当前运行状态生成等价配置，已由 networkd 管理的链路原样保留
//!   2. 先启动 networkd 并验证连通，再去动冲突服务与软件包
//!   3. 全程挂看门狗：限时内未确认自动回滚到原管理器

pub mod render;

use crate::error::Result;
use crate::log;
use crate::modules::system::run_submenu;
use crate::snapshot;
use crate::sys::distro::{Distro, Family};
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::ui;
use crate::watchdog::Watchdog;
use render::LinkPlan;
use std::io::Write;
use std::path::{Path, PathBuf};

const WATCHDOG_UNIT: &str = "vansour-netd-rollback";
const WATCHDOG_DELAY: u64 = 120;

const CONFLICT_UNITS: &[&str] = &[
    "NetworkManager",
    "networking",
    "dhcpcd",
    "connman",
    "wicked",
    "netctl",
];
const CONFLICT_PKGS_DEB: &[&str] = &[
    "network-manager",
    "ifupdown",
    "dhcpcd",
    "dhcpcd5",
    "dhcpcd-base",
    "connman",
    "wicked",
    "wicked-service",
    "netctl",
];
const CONFLICT_PKGS_RHEL: &[&str] = &[
    "NetworkManager",
    "dhcp-client",
    "connman",
    "wicked",
    "netctl",
];

fn network_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("NETD_NETWORK_DIR").unwrap_or_else(|_| "/etc/systemd/network".to_string()),
    )
}

fn state_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("NETD_STATE_DIR").unwrap_or_else(|_| "/run/vansour-netd".to_string()),
    )
}

fn watchdog_delay() -> u64 {
    std::env::var("NETD_WATCHDOG_DELAY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(WATCHDOG_DELAY)
}

fn watchdog_unit() -> String {
    std::env::var("NETD_WATCHDOG_UNIT").unwrap_or_else(|_| WATCHDOG_UNIT.to_string())
}

// ------------------------------------------------------------
// 探测
// ------------------------------------------------------------
fn have_networkd() -> bool {
    crate::sys::have_cmd("networkctl") && Path::new("/usr/lib/systemd/systemd-networkd").exists()
}

fn netd_active() -> bool {
    crate::sys::have_cmd("systemctl")
        && std::process::Command::new("systemctl")
            .args(["is-active", "--quiet", "systemd-networkd"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

fn phys_links() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "lo" || !e.path().join("device").exists() {
                continue;
            }
            out.push(name);
        }
    }
    out.sort();
    out
}

fn is_wireless(dev: &str) -> bool {
    let d = format!("/sys/class/net/{dev}");
    Path::new(&format!("{d}/wireless")).is_dir() || Path::new(&format!("{d}/phy80211")).is_dir()
}

fn mtu_of(dev: &str) -> Option<String> {
    let s = std::fs::read_to_string(format!("/sys/class/net/{dev}/mtu")).ok()?;
    let s = s.trim().to_string();
    if s.chars().all(|c| c.is_ascii_digit()) {
        Some(s)
    } else {
        None
    }
}

fn addrs(dev: &str, fam: u8) -> Vec<String> {
    let r = RealExec.capture(&cmd([
        "ip",
        "-o",
        &format!("-{fam}"),
        "addr",
        "show",
        "dev",
        dev,
        "scope",
        "global",
    ]));
    r.stdout
        .lines()
        .filter_map(|l| l.split_whitespace().nth(3).map(|s| s.to_string()))
        .collect()
}

fn gateways(fam: u8, dev: &str) -> Vec<String> {
    let r = RealExec.capture(&cmd([
        "ip",
        "-o",
        &format!("-{fam}"),
        "route",
        "show",
        "default",
        "dev",
        dev,
    ]));
    let mut out = Vec::new();
    for line in r.stdout.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        for i in 0..f.len().saturating_sub(1) {
            if f[i] == "via" {
                let g = f[i + 1].to_string();
                if !out.contains(&g) {
                    out.push(g);
                }
            }
        }
    }
    out
}

/// 除默认路由之外、带 via 的静态路由。
fn extra_routes(fam: u8, dev: &str) -> Vec<String> {
    let r = RealExec.capture(&cmd([
        "ip",
        "-o",
        &format!("-{fam}"),
        "route",
        "show",
        "dev",
        dev,
        "proto",
        "static",
    ]));
    r.stdout
        .lines()
        .filter(|l| !l.starts_with("default ") && l.contains(" via "))
        .map(|l| l.trim().to_string())
        .collect()
}

/// DHCP / 静态判定，依次看路由协议标记、networkd 自身租约、
/// NetworkManager keyfile、ifupdown、dhclient 租约。
fn dhcp_mode(dev: &str) -> bool {
    for fam in [4u8, 6] {
        let r = RealExec.capture(&cmd([
            "ip",
            "-o",
            &format!("-{fam}"),
            "route",
            "show",
            "dev",
            dev,
        ]));
        if r.stdout.contains(" proto dhcp") {
            return true;
        }
    }

    let idx = std::fs::read_to_string(format!("/sys/class/net/{dev}/ifindex"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !idx.is_empty() {
        if let Ok(t) = std::fs::read_to_string(format!("/run/systemd/netif/leases/{idx}")) {
            if t.contains("ADDRESS=") {
                return true;
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir("/etc/NetworkManager/system-connections") {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "nmconnection") {
                let t = std::fs::read_to_string(&p).unwrap_or_default();
                if t.lines()
                    .any(|l| l.trim() == format!("interface-name={dev}"))
                    && t.contains("method=auto")
                {
                    return true;
                }
            }
        }
    }

    if let Ok(t) = std::fs::read_to_string("/etc/network/interfaces") {
        for line in t.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.first() == Some(&"iface") && f.get(1) == Some(&dev) && f.get(3) == Some(&"dhcp") {
                return true;
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir("/var/lib/dhcp") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("dhclient") {
                if let Ok(t) = std::fs::read_to_string(e.path()) {
                    if t.contains(&format!("interface \"{dev}\"")) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn managed_file(dev: &str) -> Option<String> {
    if !netd_active() {
        return None;
    }
    let r = RealExec.capture(&cmd(["networkctl", "status", dev, "--no-pager"]));
    for line in r.stdout.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim() == "Network File" {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn conflict_units() -> Vec<String> {
    let mut out = Vec::new();
    for u in CONFLICT_UNITS {
        let r = RealExec.capture(&cmd([
            "systemctl",
            "show",
            "-p",
            "FragmentPath",
            &format!("{u}.service"),
        ]));
        let path = r
            .stdout
            .split_once('=')
            .map(|(_, v)| v.trim())
            .unwrap_or("");
        if !path.is_empty() {
            out.push((*u).to_string());
        }
    }
    out
}

fn pkg_installed(d: &Distro, pkg: &str) -> bool {
    match d.family {
        Family::Debian => RealExec
            .capture(&cmd(["dpkg-query", "-W", "-f=${Status}", pkg]))
            .stdout
            .contains("install ok installed"),
        Family::Rhel => RealExec.capture(&cmd(["rpm", "-q", pkg])).success(),
        _ => false,
    }
}

fn conflict_pkgs(d: &Distro) -> Vec<String> {
    let list: &[&str] = match d.family {
        Family::Debian => CONFLICT_PKGS_DEB,
        Family::Rhel => CONFLICT_PKGS_RHEL,
        _ => return Vec::new(),
    };
    list.iter()
        .filter(|p| pkg_installed(d, p))
        .map(|p| p.to_string())
        .collect()
}

// ------------------------------------------------------------
// 快照 / 回滚
// ------------------------------------------------------------
fn snapshot(dir: &Path, d: &Distro) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    crate::sys::fs::ensure_dir(dir, 0o700)?;
    snapshot::snapshot_dir(&network_dir(), &dir.join("network"))?;

    let mut states = String::new();
    for u in CONFLICT_UNITS {
        let r = RealExec.capture(&cmd(["systemctl", "is-enabled", &format!("{u}.service")]));
        let s = r.stdout.trim();
        states.push_str(&format!(
            "{u} {}\n",
            if s.is_empty() { "disabled" } else { s }
        ));
    }
    std::fs::write(dir.join("units/state"), states)?;

    let mut pkgs = String::new();
    for pkg in snapshot_pkgs(d) {
        match d.family {
            Family::Debian => {
                let v = RealExec
                    .capture(&cmd(["dpkg-query", "-W", "-f=${Version}", &pkg]))
                    .stdout;
                if !v.trim().is_empty() {
                    pkgs.push_str(&format!("{pkg}={}\n", v.trim()));
                }
            }
            Family::Rhel => {
                let v = RealExec
                    .capture(&cmd(["rpm", "-q", "--qf", "%{VERSION}-%{RELEASE}", &pkg]))
                    .stdout;
                if !v.trim().is_empty() {
                    pkgs.push_str(&format!("{pkg}={}\n", v.trim()));
                }
            }
            _ => {}
        }
    }
    std::fs::write(dir.join("packages"), pkgs)?;
    std::fs::write(
        dir.join("networkd_was_active"),
        if netd_active() { "1\n" } else { "0\n" },
    )?;
    Ok(())
}

fn snapshot_pkgs(d: &Distro) -> Vec<String> {
    let base = conflict_pkgs(d);
    if base.is_empty() {
        return base;
    }
    let refs: Vec<&str> = base.iter().map(|s| s.as_str()).collect();
    let removal = crate::sys::pkg::remove_simulate(&RealExec, d, &refs);
    let mut out = base.clone();
    for r in removal {
        let name = r
            .trim_matches(|c: char| c == '*' || c.is_whitespace())
            .to_string();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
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

    // 1) 配置目录还原：只清内容，不重建目录本身
    std::fs::create_dir_all(network_dir())?;
    snapshot::restore_dir(&dir.join("network"), &network_dir())?;

    // 2) 重装软件包（在恢复单元状态之前）
    let packages = std::fs::read_to_string(dir.join("packages")).unwrap_or_default();
    let specs: Vec<String> = packages
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|s| s.to_string())
        .collect();
    if !specs.is_empty() {
        log::info(&format!("重新安装 {} 个软件包...", specs.len()));
        let d = crate::sys::distro::detect();
        match d.family {
            Family::Debian => {
                let mut a = cmd(["apt-get", "install", "-y", "--allow-downgrades", "--"]);
                a.extend(specs.iter().cloned());
                let _ = RealExec.run(&a);
            }
            Family::Rhel => {
                let mut names: Vec<String> = specs
                    .iter()
                    .map(|s| s.split('=').next().unwrap_or(s).to_string())
                    .collect();
                names.sort();
                names.dedup();
                let mut a = cmd(["dnf", "install", "-y", "--"]);
                a.extend(names);
                let _ = RealExec.run(&a);
            }
            _ => {}
        }
    }

    // 3) 恢复单元状态
    if let Ok(text) = std::fs::read_to_string(dir.join("units/state")) {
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
                "enabled" => systemctl(&["enable", &unit]),
                "masked" => systemctl(&["mask", &unit]),
                _ => systemctl(&["disable", &unit]),
            }
        }
    }

    // 4) networkd 原本是否在跑
    let was_active = std::fs::read_to_string(dir.join("networkd_was_active"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if !was_active {
        systemctl(&["disable", "--now", "systemd-networkd"]);
        systemctl(&["disable", "--now", "systemd-networkd.socket"]);
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("units/state")) {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let (Some(u), Some(state)) = (it.next(), it.next()) else {
                continue;
            };
            if state == "enabled" {
                systemctl(&["start", &format!("{u}.service")]);
            }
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
// 验证
// ------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct Expected {
    pub dev: String,
    pub v4: Vec<String>,
    pub v6: Vec<String>,
    pub gw4: Vec<String>,
    pub gw6: Vec<String>,
}

fn export_expect() -> Vec<Expected> {
    phys_links()
        .into_iter()
        .map(|dev| Expected {
            v4: addrs(&dev, 4),
            v6: addrs(&dev, 6),
            gw4: gateways(4, &dev),
            gw6: gateways(6, &dev),
            dev,
        })
        .collect()
}

fn verify(expect: &[Expected]) -> std::result::Result<(), String> {
    if !netd_active() {
        return Err("systemd-networkd 没有在运行".to_string());
    }
    for e in expect {
        for a in e.v4.iter().chain(e.v6.iter()) {
            let r = RealExec.capture(&cmd(["ip", "-o", "addr", "show", "dev", &e.dev]));
            let needle = format!(" {a} ");
            if !r.stdout.contains(&needle) {
                return Err(format!("{} 上缺少地址 {a}", e.dev));
            }
        }
        for g in &e.gw4 {
            if !gateways(4, &e.dev).iter().any(|x| x == g) {
                return Err(format!("{} 上缺少 IPv4 默认网关 {g}", e.dev));
            }
        }
        for g in &e.gw6 {
            if !gateways(6, &e.dev).iter().any(|x| x == g) {
                return Err(format!("{} 上缺少 IPv6 默认网关 {g}", e.dev));
            }
        }
    }
    let r = RealExec.capture(&cmd(["ip", "route", "show", "default"]));
    if !r.stdout.trim().is_empty() {
        let probe = std::env::var("NETD_PROBE_NAME").unwrap_or_else(|_| "example.com".into());
        let h = RealExec.capture(&cmd(["getent", "hosts", &probe]));
        if !h.success() {
            return Err("默认路由在，但域名解析失败".to_string());
        }
    }
    Ok(())
}

fn reconfigure(plans: &[LinkPlan]) {
    if !netd_active() || !crate::sys::have_cmd("networkctl") {
        return;
    }
    for p in plans {
        let _ = RealExec.run(&cmd(["networkctl", "reconfigure", &p.dev]));
    }
}

fn plan_links() -> Vec<LinkPlan> {
    phys_links()
        .into_iter()
        .map(|dev| {
            let dhcp = dhcp_mode(&dev);
            let mut gws = gateways(4, &dev);
            gws.extend(gateways(6, &dev));
            LinkPlan {
                dhcp,
                v4: addrs(&dev, 4),
                v6: addrs(&dev, 6),
                gateways: gws,
                routes: extra_routes(4, &dev),
                mtu: mtu_of(&dev),
                dev,
            }
        })
        .collect()
}

fn plan_file(dev: &str) -> PathBuf {
    network_dir().join(format!("99-vansour-networkd-{dev}.network"))
}

fn write_plan(plan: &LinkPlan) -> Result<()> {
    let file = plan_file(&plan.dev);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::sys::fs::install_keep_mode(&file, render::render_link(plan).as_bytes())
}

// ------------------------------------------------------------
// 界面
// ------------------------------------------------------------
pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "systemd-networkd",
        &["状态查看", "启用 systemd-networkd"],
        &[status, enable],
    )
}

fn status(d: &Distro) {
    let _ = d;
    let mut out = std::io::stdout();

    ui::section(&mut out, "服务");
    if have_networkd() {
        if netd_active() {
            ui::kv(&mut out, "systemd-networkd", "运行中");
        } else {
            ui::kv(&mut out, "systemd-networkd", "已安装，未运行");
        }
    } else {
        ui::kv(
            &mut out,
            "systemd-networkd",
            "不可用（systemd 未提供 networkctl）",
        );
    }

    ui::section(&mut out, "链路");
    for dev in phys_links() {
        let mode = if dhcp_mode(&dev) {
            "DHCP  "
        } else {
            "静态  "
        };
        let file =
            managed_file(&dev).unwrap_or_else(|| "（无 .network，未被 networkd 接管）".to_string());
        let _ = writeln!(
            out,
            "  {}  {}  {}",
            ui::colored("1;36", &ui::pad_right(&dev, 14)),
            mode,
            file
        );
    }

    ui::section(&mut out, "冲突");
    let units = conflict_units();
    if units.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("无"));
    } else {
        for u in &units {
            let _ = writeln!(out, "  {} {}", ui::colored("33", "!"), u);
        }
    }
    let pkgs = conflict_pkgs(d);
    if !pkgs.is_empty() {
        let _ = writeln!(
            out,
            "  {}",
            ui::dim(&format!("可卸载的包: {}", pkgs.join(" ")))
        );
    }
}

fn enable(d: &Distro) {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();

    if !have_networkd() {
        log::err("本机没有 systemd-networkd（networkctl 不存在）。");
        log::info("Debian 上它在 systemd 包里，可用 systemctl status systemd-networkd 确认。");
        return;
    }

    let plans = plan_links();
    if plans.is_empty() {
        log::err("没有检测到物理网卡，已中止。");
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
    if let Some(bad) = crate::sys::pkg::purge_guard(&removal, crate::sys::pkg::PURGE_FORBIDDEN) {
        log::err(&format!(
            "卸载预览里包含关键包「{bad}」，已中止，未做任何修改。"
        ));
        log::info("这会连带破坏系统。请手动处理冲突服务后再试。");
        for l in removal.lines() {
            let _ = writeln!(out, "    {l}");
        }
        return;
    }

    ui::section(&mut out, "将删除的配置（全新部署）");
    let mut found = false;
    if let Ok(entries) = std::fs::read_dir(network_dir()) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("network") | Some("netdev")
                )
            })
            .collect();
        files.sort();
        for f in files {
            found = true;
            let _ = writeln!(out, "  {} {}", ui::colored("31", "-"), f.display());
        }
    }
    if !found {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    }

    ui::section(&mut out, "将生成的配置");
    for p in &plans {
        let mode = if p.dhcp {
            "DHCP"
        } else {
            "静态，复刻当前地址"
        };
        let _ = writeln!(
            out,
            "  {} {}（{}）",
            ui::colored("32", "+"),
            plan_file(&p.dev).display(),
            mode
        );
        if is_wireless(&p.dev) {
            let _ = writeln!(
                out,
                "    {}",
                ui::dim("无线链路：需要另外配置 SSID 与认证，本功能只固化地址")
            );
        }
    }

    ui::section(&mut out, "将停止并卸载的冲突服务");
    if units.is_empty() && pkgs.is_empty() {
        let _ = writeln!(out, "  {}", ui::dim("(无)"));
    } else {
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

    ui::section(&mut out, "执行顺序");
    let _ = writeln!(out, "  1. 生成 .network 配置并验证语法");
    let _ = writeln!(
        out,
        "  2. 启动 systemd-networkd，确认地址 / 网关 / 解析都还在"
    );
    let _ = writeln!(out, "  3. 验证通过后才停止并卸载冲突服务");
    let _ = writeln!(out, "  4. 挂 {} 秒看门狗，等你确认", watchdog_delay());

    println!();
    log::warn("本操作会卸载上列软件包，卸载后无法用 apt 一条命令还原（看门狗会自动重装）。");
    if !ui::confirm("确认启用 systemd-networkd?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    let dir = state_dir();
    ui::title(&mut out, "启用 systemd-networkd · 执行");
    if let Err(e) = snapshot(&dir, d) {
        log::err(&format!("无法保存现场快照，为安全起见不做任何修改: {e}"));
        return;
    }
    log::ok(&format!("现场已保存到 {}", dir.display()));

    let unit = watchdog_unit();
    let delay = watchdog_delay();
    let wd = Watchdog::new("networkd", &unit, delay, &dir);
    if let Err(e) = wd.arm() {
        log::err(&format!("{e}，为避免失联不做任何修改。"));
        let _ = wd.cleanup();
        return;
    }

    // ---- 1. 清空并生成配置 ----
    ui::section(&mut out, "清空并生成配置");
    if let Ok(entries) = std::fs::read_dir(network_dir()) {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("network") | Some("netdev")
                )
            })
            .collect();
        files.sort();
        for f in files {
            match std::fs::remove_file(&f) {
                Ok(()) => log::ok(&format!("已删除 {}", f.display())),
                Err(e) => {
                    log::err(&format!("删除 {} 失败，正在回滚... ({e})", f.display()));
                    let _ = wd.cleanup();
                    let _ = rollback(&dir);
                    return;
                }
            }
        }
    }
    for p in &plans {
        if let Err(e) = write_plan(p) {
            log::err(&format!(
                "写入 {} 失败，正在回滚... ({e})",
                plan_file(&p.dev).display()
            ));
            let _ = wd.cleanup();
            let _ = rollback(&dir);
            return;
        }
        log::ok(&format!("已生成 {}", plan_file(&p.dev).display()));
    }

    // ---- 2. 启动并验证 ----
    ui::section(&mut out, "启动并验证");
    systemctl(&["enable", "systemd-networkd.socket"]);
    if !std::process::Command::new("systemctl")
        .args(["enable", "--now", "systemd-networkd"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        log::err("启动 systemd-networkd 失败，正在回滚...");
        let _ = wd.cleanup();
        let _ = rollback(&dir);
        return;
    }

    let expect = export_expect();
    let mut why = String::new();
    let mut ok = false;
    for _ in 0..30 {
        match verify(&expect) {
            Ok(()) => {
                ok = true;
                break;
            }
            Err(e) => why = e,
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if !ok {
        log::err(&format!("验证未通过（{why}），正在回滚..."));
        let _ = wd.cleanup();
        let _ = rollback(&dir);
        return;
    }
    log::ok("networkd 已接管，地址与网关均与迁移前一致。");

    // ---- 3. 停止并卸载冲突服务 ----
    ui::section(&mut out, "移除冲突服务");
    for u in &units {
        if std::process::Command::new("systemctl")
            .args(["stop", &format!("{u}.service")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            log::ok(&format!("已停止 {u}"));
        } else {
            log::warn(&format!("停止 {u} 失败（可能本来就没在跑）"));
        }
        systemctl(&["disable", &format!("{u}.service")]);

        // ifupdown 的 stop 脚本会 flush 地址；每停一个就
        // 立刻让 networkd 重新下发一次，缩短空窗期。
        reconfigure(&plans);
    }

    if !pkgs.is_empty() {
        let refs: Vec<&str> = pkgs.iter().map(|s| s.as_str()).collect();
        let ok_remove = match d.family {
            Family::Debian => {
                let mut a = cmd(["apt-get", "remove", "-y", "--"]);
                a.extend(refs.iter().map(|s| s.to_string()));
                RealExec.run(&a).success()
            }
            Family::Rhel => {
                let mut a = cmd(["dnf", "remove", "-y", "--"]);
                a.extend(refs.iter().map(|s| s.to_string()));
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
        if !ok_remove {
            log::err("卸载失败，正在回滚...");
            let _ = wd.cleanup();
            let _ = rollback(&dir);
            return;
        }
        log::ok(&format!("已卸载: {}", pkgs.join(" ")));
    }

    reconfigure(&plans);

    let mut post = String::new();
    let mut post_ok = false;
    for n in 0..15 {
        match verify(&expect) {
            Ok(()) => {
                post_ok = true;
                break;
            }
            Err(e) => post = e,
        }
        if n == 0 {
            reconfigure(&plans);
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if !post_ok {
        log::err(&format!("卸载冲突服务后验证失败（{post}），正在回滚..."));
        let _ = wd.cleanup();
        let _ = rollback(&dir);
        return;
    }
    log::ok("卸载后复验通过，网络仍然正常。");

    // ---- 4. 确认 ----
    ui::section(&mut out, "确认网络");
    println!();
    log::warn("请立刻用另一个窗口测试 SSH 能否重连、能否上网。");
    log::warn(&format!(
        "若 {} 秒内没有回来确认，将自动回滚到迁移前。",
        delay
    ));
    println!();
    if ui::confirm("网络是否正常？", true) {
        let _ = wd.confirm();
        let _ = wd.cleanup();
        log::ok("已确认，看门狗已撤销。");
    } else {
        log::info("正在立即回滚（不等看门狗）...");
        let _ = wd.cleanup();
        let _ = rollback(&dir);
        return;
    }

    ui::section(&mut out, "完成");
    for dev in phys_links() {
        let a = addrs(&dev, 4).first().cloned().unwrap_or_default();
        let g = gateways(4, &dev).first().cloned().unwrap_or_default();
        ui::kv(
            &mut out,
            &dev,
            &format!("{a}  {}网关 {g}{}", ui::dim(""), ui::dim("")),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_lists_contain_key_managers() {
        assert!(CONFLICT_UNITS.contains(&"NetworkManager"));
        assert!(CONFLICT_PKGS_DEB.contains(&"network-manager"));
    }
}
