//! 模块: systemd-resolved。
//!
//! 三件事：
//!   1. 让 resolved 接管 /etc/resolv.conf（指向它维护的 stub 的符号链接）
//!   2. 识别并卸载抢 53 端口的本地解析器
//!   3. 上游固定 Cloudflare + Google（明文），不提供选择，不启用 DoT
//!
//! DNS 的失败模式比断网更难察觉（能 ping IP 不能开网页），所以每一步
//! 都用真实查询验证，不能只看服务状态。

use crate::error::Result;
use crate::log;
use crate::modules::system::run_submenu;
use crate::snapshot::FileSnapshot;
use crate::sys::distro::{Distro, Family};
use crate::sys::exec::{Exec, RealExec, cmd};
use crate::sys::fs;
use crate::ui;
use crate::watchdog::{self, Watchdog};
use std::io::Write;
use std::path::{Path, PathBuf};

const WATCHDOG_UNIT: &str = "vansour-resolved-rollback";
const WATCHDOG_DELAY: u64 = 120;

// 旧版在 6dc8ef1 整段替换时被连带删除，此后一直缺失，
// 导致冲突解析器检测恒为空、卸载安全闸失效。此处按 cccbf16 原样恢复。
const CONFLICT_UNITS: &[&str] = &[
    "dnsmasq",
    "unbound",
    "named",
    "pdns-recursor",
    "coredns",
    "stubby",
    "dnscrypt-proxy",
];
const CONFLICT_PKGS_DEB: &[&str] = &[
    "dnsmasq",
    "dnsmasq-base",
    "unbound",
    "unbound-anchor",
    "bind9",
    "bind9-daemon",
    "pdns-recursor",
    "stubby",
    "dnscrypt-proxy",
];
const CONFLICT_PKGS_RHEL: &[&str] = &[
    "dnsmasq",
    "unbound",
    "bind",
    "bind-utils",
    "pdns-recursor",
    "stubby",
    "dnscrypt-proxy",
];
const PURGE_FORBIDDEN: &[&str] = crate::sys::pkg::PURGE_FORBIDDEN;
const PROBE_NAME_DEFAULT: &str = "example.com";

const DNS_V4: &[&str] = &["1.1.1.1", "1.0.0.1", "8.8.8.8", "8.8.4.4"];
const DNS_V6: &[&str] = &[
    "2606:4700:4700::1111",
    "2606:4700:4700::1001",
    "2001:4860:4860::8888",
    "2001:4860:4860::8844",
];

fn env_path(key: &str, default: &str) -> PathBuf {
    PathBuf::from(std::env::var(key).unwrap_or_else(|_| default.to_string()))
}

fn conf_file() -> PathBuf {
    env_path("RESOLVED_CONF_FILE", "/etc/systemd/resolved.conf")
}
fn dropin_dir() -> PathBuf {
    env_path("RESOLVED_DROPIN_DIR", "/etc/systemd/resolved.conf.d")
}
fn our_dropin() -> PathBuf {
    std::env::var("RESOLVED_OUR_DROPIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dropin_dir().join("99-vansour-resolved.conf"))
}

/// 「本工具已接管」：主配置不存在，且我们自己的 drop-in 存在。
/// 只看主配置会把别处维护的上游误判成本工具的成果。
pub fn taken_over(main_conf_exists: bool, our_dropin_exists: bool) -> bool {
    !main_conf_exists && our_dropin_exists
}
fn stub() -> PathBuf {
    env_path("RESOLVED_STUB", "/run/systemd/resolve/stub-resolv.conf")
}
fn state_dir() -> PathBuf {
    env_path("RESOLVED_STATE_DIR", "/run/vansour-resolved")
}
fn resolv_conf() -> PathBuf {
    env_path("RESOLV_CONF", "/etc/resolv.conf")
}
fn probe_name() -> String {
    std::env::var("RESOLVED_PROBE_NAME").unwrap_or_else(|_| PROBE_NAME_DEFAULT.to_string())
}
fn watchdog_delay() -> u64 {
    std::env::var("RESOLVED_WATCHDOG_DELAY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(WATCHDOG_DELAY)
}

// ------------------------------------------------------------
// 探测
// ------------------------------------------------------------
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

fn resolved_installed() -> bool {
    unit_installed("systemd-resolved") && crate::sys::have_cmd("resolvectl")
}

fn resolved_active() -> bool {
    crate::sys::have_cmd("systemctl")
        && std::process::Command::new("systemctl")
            .args(["is-active", "--quiet", "systemd-resolved"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

fn have_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir() && crate::sys::have_cmd("systemctl")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvMode {
    Stub,
    Uplink,
    Static,
    Other,
    Missing,
}

impl ResolvMode {
    pub fn label(self) -> &'static str {
        match self {
            ResolvMode::Stub => "stub-resolv.conf（推荐，含 search 域）",
            ResolvMode::Uplink => "resolv.conf（直连上游，绕过本地桩）",
            ResolvMode::Static => "/usr/lib/systemd/resolv.conf（仅桩地址）",
            ResolvMode::Other => "普通文件（由其它程序管理）",
            ResolvMode::Missing => "不存在",
        }
    }
}

pub fn resolv_mode_at(path: &Path) -> ResolvMode {
    if let Ok(target) = std::fs::read_link(path) {
        let target = std::fs::canonicalize(path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| target.display().to_string());
        if target.contains("/systemd/resolve/stub-resolv.conf") {
            return ResolvMode::Stub;
        }
        if target.contains("/systemd/resolve/resolv.conf") {
            return ResolvMode::Uplink;
        }
        if target.contains("/systemd/resolv.conf") {
            return ResolvMode::Static;
        }
        return ResolvMode::Other;
    }
    if path.is_file() {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let first_ns = text.lines().find_map(|l| {
            let t = l.trim_start();
            t.strip_prefix("nameserver")?
                .split_whitespace()
                .next()
                .map(|s| s.to_string())
        });
        if first_ns.as_deref() == Some("127.0.0.53") {
            return ResolvMode::Stub;
        }
        return ResolvMode::Other;
    }
    ResolvMode::Missing
}

fn resolv_mode() -> ResolvMode {
    resolv_mode_at(&resolv_conf())
}

fn port53_holders() -> Vec<String> {
    if !crate::sys::have_cmd("ss") {
        return Vec::new();
    }
    let r = RealExec.capture(&cmd(["ss", "-Hlntup", "sport = :53"]));
    let mut out = Vec::new();
    for line in r.stdout.lines() {
        if line.contains("systemd-resolve") {
            continue;
        }
        if let Some(pos) = line.find("users:((") {
            let rest = &line[pos + 8..];
            let name = rest.split('"').nth(1).unwrap_or("");
            if !name.is_empty() && !out.iter().any(|x: &String| x == name) {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out
}

fn has_ipv4() -> bool {
    let r = RealExec.capture(&cmd(["ip", "-4", "route", "show", "default"]));
    !r.stdout.trim().is_empty()
}

fn has_ipv6() -> bool {
    let r = RealExec.capture(&cmd(["ip", "-6", "route", "show", "default"]));
    !r.stdout.trim().is_empty()
}

pub fn upstream_dns(has4: bool, has6: bool) -> Vec<String> {
    let mut out = Vec::new();
    if has4 {
        out.extend(DNS_V4.iter().map(|s| s.to_string()));
    }
    if has6 {
        out.extend(DNS_V6.iter().map(|s| s.to_string()));
    }
    if out.is_empty() {
        out.extend(DNS_V4.iter().map(|s| s.to_string()));
    }
    out
}

fn probe_system() -> bool {
    RealExec
        .capture(&cmd(["getent", "hosts", &probe_name()]))
        .success()
}

/// 0 = 可用，1 = 不可用，2 = 没有查询工具
fn probe_server(server: &str) -> u8 {
    let probe = probe_name();
    if crate::sys::have_cmd("dig") {
        let r = RealExec.capture(&cmd([
            "dig",
            "+short",
            "+time=3",
            "+tries=1",
            &format!("@{server}"),
            &probe,
            "A",
        ]));
        return if r.success() && !r.stdout.trim().is_empty() {
            0
        } else {
            1
        };
    }
    if crate::sys::have_cmd("host") {
        let r = RealExec.capture(&cmd(["host", "-W", "3", &probe, server]));
        return if r.success() && r.stdout.contains("has address") {
            0
        } else {
            1
        };
    }
    let (out, is_busybox) = if crate::sys::have_cmd("nslookup") {
        (
            RealExec.capture(&cmd(["nslookup", &probe, server])).stdout,
            false,
        )
    } else if crate::sys::have_cmd("busybox") {
        (
            RealExec
                .capture(&cmd(["busybox", "nslookup", &probe, server]))
                .stdout,
            true,
        )
    } else {
        return 2;
    };
    let lower = out.to_lowercase();
    if [
        "timed out",
        "no servers could be reached",
        "servfail",
        "refused",
        "nxdomain",
        "can't find",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return 1;
    }
    if is_busybox {
        if out.contains("Name:") { 0 } else { 1 }
    } else if out.contains("Non-authoritative answer") {
        0
    } else {
        1
    }
}

fn nss_ok_at(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.lines()
        .find(|l| l.split_whitespace().next() == Some("hosts:"))
        .map(|l| l.contains("resolve"))
        .unwrap_or(false)
}

fn nss_ok() -> bool {
    nss_ok_at(&nsswitch())
}

fn nsswitch() -> PathBuf {
    env_path("NSSWITCH_CONF", "/etc/nsswitch.conf")
}

/// 在 hosts 行的 dns 之前插入 resolve。只改 hosts 行，其余逐字节保留。
pub fn insert_nss_resolve(text: &str) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let mut fields = body.split_whitespace();
        if done || fields.next() != Some("hosts:") {
            out.push_str(line);
            continue;
        }
        let rest: Vec<&str> = fields.collect();
        if !rest.contains(&"resolve") {
            let mut new: Vec<&str> = Vec::new();
            let mut inserted = false;
            for f in &rest {
                if !inserted && *f == "dns" {
                    new.push("resolve");
                    inserted = true;
                }
                new.push(f);
            }
            if !inserted {
                new.push("resolve");
            }
            out.push_str(&format!("hosts: {}", new.join(" ")));
            if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
        done = true;
    }
    if !done {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("hosts: files resolve dns\n");
    }
    out
}

fn apply_nss() -> Result<()> {
    let path = nsswitch();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    if nss_ok_at(&path) {
        return Ok(());
    }
    fs::install_keep_mode(&path, insert_nss_resolve(&text).as_bytes())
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
pub fn render_dropin(dns: &[String]) -> String {
    let mut s = String::new();
    s.push_str("# 由 Linux 一键配置脚本生成，请勿手工编辑\n");
    s.push_str("# 生成方式: 「systemd-resolved → 启用 systemd-resolved」\n");
    s.push_str("[Resolve]\n");
    if !dns.is_empty() {
        s.push_str(&format!("DNS={}\n", dns.join(" ")));
    }
    // 默认值会退到编译进二进制的公共 DNS，与「保留现状」相悖
    s.push_str("FallbackDNS=\n");
    s
}

fn write_dropin(dns: &[String]) -> Result<()> {
    fs::install_keep_mode(&our_dropin(), render_dropin(dns).as_bytes())
}

fn verify() -> std::result::Result<(), String> {
    if !resolved_active() {
        return Err("systemd-resolved 没有在运行".to_string());
    }
    let mode = resolv_mode();
    if mode != ResolvMode::Stub {
        return Err(format!("resolv.conf 未指向 stub（当前 {}）", mode.label()));
    }
    if !nss_ok() {
        return Err("nsswitch.conf 的 hosts 行里没有 resolve".to_string());
    }
    for _ in 0..10 {
        if probe_system() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    Err(format!("域名解析失败（{}）", probe_name()))
}

// ------------------------------------------------------------
// 快照 / 回滚
// ------------------------------------------------------------
fn snapshot(dir: &Path) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    fs::ensure_dir(dir, 0o700)?;

    let rc = resolv_conf();
    if rc.exists() || rc.symlink_metadata().is_ok() {
        copy_any(&rc, &dir.join("resolv.conf"))?;
        std::fs::write(dir.join("resolv_existed"), b"1\n")?;
    } else {
        std::fs::write(dir.join("resolv_existed"), b"0\n")?;
    }

    let enabled = RealExec.capture(&cmd(["systemctl", "is-enabled", "systemd-resolved"]));
    let enabled = if enabled.stdout.trim().is_empty() {
        "disabled".to_string()
    } else {
        enabled.stdout.trim().to_string()
    };
    std::fs::write(dir.join("resolved_was_enabled"), format!("{enabled}\n"))?;
    std::fs::write(
        dir.join("resolved_was_active"),
        if resolved_active() { "1\n" } else { "0\n" },
    )?;

    let mut victims = vec![conf_file(), our_dropin(), nsswitch()];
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
    let mut packages = String::new();
    for p in snapshot_pkgs() {
        match d.family {
            Family::Debian => {
                let v = RealExec
                    .capture(&cmd(["dpkg-query", "-W", "-f=${Version}", &p]))
                    .stdout;
                if !v.trim().is_empty() {
                    packages.push_str(&format!("{p}={}\n", v.trim()));
                }
            }
            Family::Rhel => {
                let v = RealExec
                    .capture(&cmd(["rpm", "-q", "--qf", "%{VERSION}-%{RELEASE}", &p]))
                    .stdout;
                if !v.trim().is_empty() && !v.contains("not installed") {
                    packages.push_str(&format!("{p}={}\n", v.trim()));
                }
            }
            _ => {}
        }
    }
    std::fs::write(dir.join("packages"), packages)?;
    Ok(())
}

fn snapshot_pkgs() -> Vec<String> {
    let d = crate::sys::distro::detect();
    let base = conflict_pkgs(&d);
    if base.is_empty() {
        return base;
    }
    let refs: Vec<&str> = base.iter().map(|s| s.as_str()).collect();
    let mut out = base.clone();
    for r in crate::sys::pkg::remove_simulate(&RealExec, &d, &refs) {
        if !r.is_empty() && !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

fn copy_any(src: &Path, dst: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(src)
        && meta.file_type().is_symlink()
    {
        let target = std::fs::read_link(src)?;
        let _ = std::fs::remove_file(dst);
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    std::fs::copy(src, dst)?;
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

    // 1) resolv.conf 立即还原 —— 解析能力恢复得越早越好
    let rc = resolv_conf();
    let existed = std::fs::read_to_string(dir.join("resolv_existed"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if existed {
        let _ = std::fs::remove_file(&rc);
        let _ = copy_any(&dir.join("resolv.conf"), &rc);
    } else {
        let _ = std::fs::remove_file(&rc);
    }

    // 2) 配置还原
    if let Ok(manifest) = std::fs::read_to_string(dir.join("conf/items")) {
        let mut items = Vec::new();
        for line in manifest.lines() {
            let mut it = line.splitn(3, '\t');
            if let (Some(_), Some(existed), Some(path)) = (it.next(), it.next(), it.next()) {
                items.push((PathBuf::from(path), existed == "1"));
            }
        }
        let snap = FileSnapshot::from_parts(dir.join("conf"), items);
        snap.restore()?;
    }

    // 3) 重装软件包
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

    // 4) 冲突单元状态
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

    // 5) resolved 回到原状态
    if let Ok(s) = std::fs::read_to_string(dir.join("resolved_was_enabled")) {
        match s.trim() {
            "enabled" => systemctl(&["enable", "systemd-resolved"]),
            "masked" => systemctl(&["mask", "systemd-resolved"]),
            _ => systemctl(&["disable", "systemd-resolved"]),
        }
    }
    let was_active = std::fs::read_to_string(dir.join("resolved_was_active"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if was_active {
        systemctl(&["restart", "systemd-resolved"]);
    } else {
        systemctl(&["stop", "systemd-resolved"]);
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
pub fn menu(id: &'static str, d: &Distro) -> i32 {
    let _ = id;
    run_submenu(
        d,
        "systemd-resolved",
        &["状态查看", "启用 systemd-resolved"],
        &[status, enable],
    )
}

fn status(d: &Distro) {
    let _ = d;
    let mut out = std::io::stdout();
    let mode = resolv_mode();

    ui::section(&mut out, "服务");
    if resolved_installed() {
        if resolved_active() {
            ui::kv(&mut out, "systemd-resolved", "运行中");
        } else {
            ui::kv(&mut out, "systemd-resolved", "已安装，未运行");
        }
    } else {
        ui::kv(&mut out, "systemd-resolved", "未安装");
    }
    if have_systemd() {
        let r = RealExec.capture(&cmd(["systemctl", "is-enabled", "systemd-resolved"]));
        let v = if r.stdout.trim().is_empty() {
            "未知"
        } else {
            r.stdout.trim()
        };
        ui::kv(&mut out, "开机自启", v);
    } else {
        ui::kv(&mut out, "systemd", "未运行");
    }

    ui::section(&mut out, "resolv.conf");
    ui::kv(&mut out, "路径", &resolv_conf().display().to_string());
    ui::kv(&mut out, "模式", mode.label());
    if let Ok(t) = std::fs::read_link(resolv_conf()) {
        ui::kv(&mut out, "指向", &t.display().to_string());
    }

    ui::section(&mut out, "上游 DNS（启用时将写入的固定值）");
    let dns = upstream_dns(has_ipv4(), has_ipv6());
    ui::kv(&mut out, "Cloudflare / Google", &dns.join(" "));
    ui::kv(
        &mut out,
        "地址族",
        &format!(
            "IPv4 {} / IPv6 {}",
            if has_ipv4() { "有" } else { "无" },
            if has_ipv6() { "有" } else { "无" }
        ),
    );
    if nss_ok() {
        ui::kv(&mut out, "NSS", "nsswitch.conf 已启用 resolve");
    } else {
        ui::kv(
            &mut out,
            "NSS",
            "nsswitch.conf 的 hosts 行没有 resolve —— 普通程序不会走 resolved",
        );
    }

    ui::section(&mut out, "解析自测");
    if probe_system() {
        ui::kv(&mut out, &probe_name(), "解析正常");
    } else {
        ui::kv(&mut out, &probe_name(), "解析失败");
    }

    ui::section(&mut out, "冲突的本地解析器");
    let units = conflict_units();
    let holders = port53_holders();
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
                "  {} 53 端口被占用: {}",
                ui::colored("33", "!"),
                holders.join(" ")
            );
        }
    }
}

fn enable(d: &Distro) {
    if let Err(e) = crate::sys::require_root() {
        log::die(&e.to_string());
    }
    let mut out = std::io::stdout();

    if !have_systemd() {
        log::err("当前系统没有运行 systemd，无法使用 systemd-resolved。");
        log::info("非 systemd 系统请用 unbound / dnsmasq 这类独立解析器。");
        return;
    }

    // 已经是目标状态就不折腾
    if resolved_active()
        && resolv_mode() == ResolvMode::Stub
        && taken_over(conf_file().exists(), our_dropin().exists())
        && probe_system()
    {
        log::info("systemd-resolved 已经在运行，resolv.conf 已指向 stub，解析正常。");
        log::info(&format!(
            "无需重复启用；上游由本模块写入的 {} 决定。",
            our_dropin().display()
        ));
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

    let holders = port53_holders();
    if !holders.is_empty() {
        log::warn(&format!("53 端口被这些程序占用: {}", holders.join(" ")));
        log::warn("它们可能与 resolved 争抢 53 端口，启用后解析可能不稳定。");
    }

    // ---- 可达性探测 ----
    ui::title(&mut out, "探测上游 DNS");
    let upstream = upstream_dns(has_ipv4(), has_ipv6());
    let mut unreachable: Vec<String> = Vec::new();
    let mut need_skip = false;
    for ip in &upstream {
        match probe_server(ip) {
            0 => log::ok(&format!("{ip} 响应正常")),
            2 => {
                need_skip = true;
                break;
            }
            _ => {
                log::warn(&format!("{ip} 无响应"));
                unreachable.push(ip.clone());
            }
        }
    }
    if need_skip {
        log::info("系统未装 dig/nslookup/host，跳过直连探测，改由应用后验证。");
    } else if !unreachable.is_empty() {
        log::warn(&format!("以下 DNS 无响应: {}", unreachable.join(" ")));
        if !ui::confirm("仍要继续吗?", false) {
            log::info("已取消，未做任何修改。");
            return;
        }
    }

    // ---- 预览 ----
    ui::title(&mut out, "启用 systemd-resolved · 确认");
    ui::section(&mut out, "当前状态");
    ui::kv(
        &mut out,
        "服务",
        if resolved_active() {
            "运行中"
        } else {
            "未运行"
        },
    );
    ui::kv(&mut out, "resolv.conf", resolv_mode().label());
    ui::kv(
        &mut out,
        "IPv4 / IPv6",
        &format!(
            "{} / {}",
            if has_ipv4() { "有" } else { "无" },
            if has_ipv6() { "有" } else { "无" }
        ),
    );
    ui::kv(&mut out, "服务商", "Cloudflare + Google（固定）");

    ui::section(&mut out, "将写入的上游 DNS（明文）");
    for ip in &upstream {
        let _ = writeln!(out, "  {}", ui::colored("1;36", ip));
    }

    ui::section(&mut out, "将执行");
    let _ = writeln!(out, "  1. 写入 {}", our_dropin().display());
    let _ = writeln!(out, "  2. 启用并启动 systemd-resolved");
    let _ = writeln!(
        out,
        "  3. 把 {} 指向 stub-resolv.conf",
        resolv_conf().display()
    );
    let _ = writeln!(out, "  4. 真实查询验证，失败自动回滚");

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

    ui::section(&mut out, "将删除的配置（全新部署）");
    let mut found_conf = false;
    if conf_file().exists() {
        found_conf = true;
        let _ = writeln!(
            out,
            "  {} {}",
            ui::colored("31", "-"),
            conf_file().display()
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

    ui::section(&mut out, "不会改动");
    let _ = writeln!(out, "  {}", ui::dim("不启用 DoT，只走明文 53 端口"));
    let _ = writeln!(
        out,
        "  {}",
        ui::dim(&format!(
            "{} 会改成指向 stub 的符号链接（原内容已快照）",
            resolv_conf().display()
        ))
    );
    if !nss_ok() {
        let _ = writeln!(
            out,
            "\n  {} 将在 hosts 行的 dns 之前加入 resolve（原文件已快照）",
            nsswitch().display()
        );
    }

    println!();
    log::warn("启用后若解析失败，症状是「能 ping IP 但打不开网页」，请留意。");
    if !ui::confirm("确认启用?", false) {
        log::info("已取消，未做任何修改。");
        return;
    }

    // ---- 快照 + 看门狗 ----
    let dir = state_dir();
    ui::title(&mut out, "启用 systemd-resolved · 执行");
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
        "resolved",
        &std::env::var("RESOLVED_WATCHDOG_UNIT").unwrap_or_else(|_| WATCHDOG_UNIT.into()),
        watchdog_delay(),
        &dir,
    );
    if let Err(e) = wd.arm() {
        log::err(&format!("{e}"));
        let _ = wd.cleanup();
        return;
    }

    // ---- 1. 安装 ----
    if !resolved_installed() {
        ui::section(&mut out, "安装 systemd-resolved");
        let _ = crate::sys::pkg::refresh(&RealExec, d);
        // libnss-resolve 是 Recommends，--no-install-recommends 不会带上；
        // 缺了它 nsswitch 里永远不会出现 resolve，后面的验证必然失败。
        let pkgs: &[&str] = match d.family {
            Family::Debian => &["systemd-resolved", "libnss-resolve"],
            _ => &["systemd-resolved"],
        };
        if !crate::sys::pkg::install(&RealExec, d, pkgs) || !resolved_installed() {
            log::err("安装 systemd-resolved 失败，正在回滚...");
            wd.disarm();
            let _ = rollback(&dir);
            return;
        }
        log::ok("已安装 systemd-resolved");
    }

    // ---- 2. 清空并写入 ----
    ui::section(&mut out, "清空并写入配置");
    let _ = std::fs::remove_file(conf_file());
    let _ = fs::clear_dir_keep(&dropin_dir(), Some(&our_dropin()));
    log::ok(&format!(
        "已清空 {} 与 {}",
        conf_file().display(),
        dropin_dir().display()
    ));

    if let Err(e) = write_dropin(&upstream) {
        log::err(&format!(
            "写入 {} 失败，正在回滚... ({e})",
            our_dropin().display()
        ));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok(&format!("已写入上游 DNS: {}", upstream.join(" ")));

    if !nss_ok() {
        match apply_nss() {
            Ok(()) => log::ok(&format!(
                "已在 {} 的 hosts 行加入 resolve",
                nsswitch().display()
            )),
            Err(e) => log::warn(&format!(
                "更新 {} 失败（{e}）；解析验证会因此失败并触发回滚",
                nsswitch().display()
            )),
        }
    }

    // ---- 3. 启动 ----
    ui::section(&mut out, "启动服务");
    systemctl(&["enable", "systemd-resolved"]);
    if !std::process::Command::new("systemctl")
        .args(["restart", "systemd-resolved"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        log::err("启动 systemd-resolved 失败，正在回滚...");
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok("服务已启动");

    // ---- 4. 切换 resolv.conf ----
    let mut ready = false;
    for _ in 0..20 {
        if std::fs::metadata(stub())
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !ready {
        log::err(&format!("没有生成 {}，正在回滚...", stub().display()));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }

    ui::section(&mut out, "切换 resolv.conf");
    if let Err(e) = fs::replace_symlink(&stub(), &resolv_conf()) {
        log::err(&format!(
            "写入 {} 失败，正在回滚... ({e})",
            resolv_conf().display()
        ));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok(&format!("已指向 {}", stub().display()));

    // ---- 5. 验证 ----
    ui::section(&mut out, "验证解析");
    if let Err(why) = verify() {
        log::err(&format!("验证未通过（{why}），正在回滚..."));
        wd.disarm();
        let _ = rollback(&dir);
        return;
    }
    log::ok("解析正常，systemd-resolved 已接管。");

    // ---- 6. 卸载冲突服务 ----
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

    // ---- 7. 确认 ----
    ui::section(&mut out, "确认解析");
    println!();
    log::warn("请立刻在另一个窗口测试: getent hosts example.com / 打开网页。");
    log::warn(&format!(
        "若 {} 秒内没有回来确认，将自动回滚。",
        watchdog_delay()
    ));
    println!();
    if ui::confirm("解析是否正常？", true) {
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
    ui::kv(&mut out, "resolv.conf", resolv_mode().label());
    ui::kv(
        &mut out,
        "上游 DNS",
        &upstream_dns(has_ipv4(), has_ipv6()).join(" "),
    );
    ui::kv(&mut out, "传输方式", "明文 53（未启用 DoT）");
    if !nss_ok() {
        println!();
        log::warn("nsswitch.conf 里没有 resolve，普通程序仍不会使用 systemd-resolved。");
        log::info("请手动在 /etc/nsswitch.conf 的 hosts 行加入 resolve。");
    }
    ui::kv(
        &mut out,
        "清除本工具配置",
        &format!("rm -f {}", our_dropin().display()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropin_clears_fallback() {
        let s = render_dropin(&["1.1.1.1".to_string()]);
        assert!(s.contains("[Resolve]"));
        assert!(s.contains("DNS=1.1.1.1"));
        assert!(s.contains("FallbackDNS=\n"));
    }

    #[test]
    fn upstream_prefers_present_families() {
        assert_eq!(
            upstream_dns(true, false),
            DNS_V4.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );
        let both = upstream_dns(true, true);
        assert_eq!(both.len(), 8);
        let none = upstream_dns(false, false);
        assert_eq!(none.len(), 4);
    }

    #[test]
    fn resolv_mode_detection() {
        let dir = std::env::temp_dir().join(format!("lt-resolv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let plain = dir.join("plain.conf");
        std::fs::write(&plain, "nameserver 8.8.8.8\n").unwrap();
        assert_eq!(resolv_mode_at(&plain), ResolvMode::Other);

        let stub_like = dir.join("stub.conf");
        std::fs::write(&stub_like, "nameserver 127.0.0.53\nsearch lan\n").unwrap();
        assert_eq!(resolv_mode_at(&stub_like), ResolvMode::Stub);

        assert_eq!(resolv_mode_at(&dir.join("missing")), ResolvMode::Missing);

        // 真实布局：/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf
        let sysdir = dir.join("systemd/resolve");
        std::fs::create_dir_all(&sysdir).unwrap();
        let stub_target = sysdir.join("stub-resolv.conf");
        std::fs::write(&stub_target, "nameserver 127.0.0.53\n").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&stub_target, &link).unwrap();
        assert_eq!(resolv_mode_at(&link), ResolvMode::Stub);

        let uplink_target = sysdir.join("resolv.conf");
        std::fs::write(&uplink_target, "nameserver 8.8.8.8\n").unwrap();
        let link2 = dir.join("link2");
        std::os::unix::fs::symlink(&uplink_target, &link2).unwrap();
        assert_eq!(resolv_mode_at(&link2), ResolvMode::Uplink);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn conflict_lists_nonempty() {
        // 恢复后的数组必须真的包含这些解析器
        assert!(CONFLICT_UNITS.contains(&"dnsmasq"));
        assert!(CONFLICT_PKGS_DEB.contains(&"unbound"));
        assert!(CONFLICT_PKGS_RHEL.contains(&"bind"));
        assert!(PURGE_FORBIDDEN.contains(&"systemd"));
    }

    #[test]
    fn nss_parse() {
        let dir = std::env::temp_dir().join(format!("lt-nss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("nsswitch.conf");
        std::fs::write(&f, "passwd: files\nhosts: files dns resolve myhostname\n").unwrap();
        assert!(nss_ok_at(&f));
        std::fs::write(&f, "hosts: files dns\n").unwrap();
        assert!(!nss_ok_at(&f));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod tests_nss {
    use super::*;

    #[test]
    fn inserts_resolve_before_dns() {
        let s = insert_nss_resolve("passwd: files\nhosts: files dns\n");
        assert_eq!(s, "passwd: files\nhosts: files resolve dns\n");
    }

    #[test]
    fn keeps_existing_resolve() {
        let src = "hosts: files myhostname resolve [!UNAVAIL=return] dns\n";
        assert_eq!(insert_nss_resolve(src), src);
    }

    #[test]
    fn appends_when_no_dns() {
        let s = insert_nss_resolve("hosts: files myhostname\n");
        assert!(s.contains("hosts: files myhostname resolve"));
    }

    #[test]
    fn adds_hosts_line_when_absent() {
        let s = insert_nss_resolve("passwd: files\n");
        assert!(s.ends_with("hosts: files resolve dns\n"));
    }

    #[test]
    fn preserves_other_lines_verbatim() {
        let src = "# c\npasswd: files\ngroup: files\nhosts: files dns\nnetworks: files\n";
        let out = insert_nss_resolve(src);
        assert!(out.contains("# c\npasswd: files\ngroup: files\n"));
        assert!(out.ends_with("networks: files\n"));
        assert!(out.contains("hosts: files resolve dns\n"));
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
